//! The connection against rules that hold in whatever order connects,
//! disconnects, lost links and commands come in, on a device that may leave
//! `APP_START` or the device query unanswered, refuse to be opened or take long
//! to close.
//!
//! Every step of the device takes a multiple of 10 ms and call k of a plan
//! starts at 10 * n + k ms, so it is always clear which of two came first.

mod common;

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use common::{KEY, Random, device_info_frame, poll_once, self_info_frame};
use meshcore::transport::BoxFuture;
use meshcore::{Error, Event, FrameWriter, Link, LinkEvent, MeshCore, Options, Transport};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout};

const OPENS: Duration = Duration::from_millis(70);
const WRITES: Duration = Duration::from_millis(30);
const REPLIES: Duration = Duration::from_millis(30);
const CLOSES: Duration = Duration::from_millis(50);
/// Longer than a connect waits for the link before to close (5 s).
const CLOSES_SLOWLY: Duration = Duration::from_secs(7);

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// What comes in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Connect,
    /// Given up after this time.
    ConnectFor(Duration),
    Disconnect,
    DisconnectFor(Duration),
    /// The link drops.
    Drop,
    Battery,
    /// A command that is polled again only after this time, or dropped then.
    Held(Duration, bool),
    Fetch,
    StopFetch,
}

impl Call {
    const fn connects(self) -> bool {
        matches!(self, Self::Connect | Self::ConnectFor(_))
    }

    const fn disconnects(self) -> bool {
        matches!(self, Self::Disconnect | Self::DisconnectFor(_))
    }

    fn random(random: &mut Random) -> Self {
        match random.below(12) {
            0 | 1 => Self::Connect,
            2 => Self::ConnectFor(ms(10 * random.below(16))),
            3 | 4 => Self::Disconnect,
            5 => Self::DisconnectFor(ms(10 * random.below(16))),
            6 => Self::Drop,
            7 => Self::Battery,
            8 | 9 => Self::Held(ms(10 * random.below(80)), random.below(2) == 0),
            10 => Self::Fetch,
            _ => Self::StopFetch,
        }
    }
}

/// What the device does otherwise than usual: bit n stands for the nth open or
/// link, counted from 0 and modulo 16.
#[derive(Clone, Copy, Debug, Default)]
struct World {
    /// Links on which `APP_START` gets no answer.
    silent: u16,
    /// Links on which the device query gets none.
    no_info: u16,
    /// Links that take long to close.
    slow: u16,
    /// Opens that fail.
    refused: u16,
}

impl World {
    fn random(random: &mut Random) -> Self {
        let mut bits = || match random.below(4) {
            0 => (random.below(1 << 16) & random.below(1 << 16)) as u16,
            1 => 1 << random.below(4),
            _ => 0,
        };
        Self {
            silent: bits(),
            no_info: bits(),
            slow: bits(),
            refused: bits(),
        }
    }
}

fn has(bits: u16, number: usize) -> bool {
    (bits >> (number % 16)) & 1 == 1
}

/// What the device has seen.
#[derive(Default)]
struct Seen {
    world: World,
    in_use: bool,
    /// Opened while it was in use.
    opened_in_use: bool,
    /// The opens: when, and whether they failed.
    opens: Vec<(Instant, bool)>,
    /// When each link came up, whether it was dropped, and what to send on.
    links: Vec<(Instant, bool, mpsc::Sender<LinkEvent>)>,
    /// The frames: when each began to go out, on which link, its command.
    frames: Vec<(Instant, usize, u8)>,
    /// Whether messages wait, and when each was handed out.
    messages_wait: bool,
    messages: Vec<Instant>,
}

#[derive(Clone, Default)]
struct Radio(Arc<Mutex<Seen>>);

impl Radio {
    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap()
    }

    /// The link that came up last, counted from 1 (0: none did).
    fn link(&self) -> usize {
        self.seen().links.len()
    }

    fn drop_link(&self) {
        if let Some((_, dropped, link)) = self.seen().links.last_mut()
            && !link.is_closed()
        {
            *dropped = true;
            let _ = link.try_send(LinkEvent::Closed("dropped".into()));
        }
    }
}

/// The device's port from the start of an open to the end of closing.
struct Port(Radio);

impl Drop for Port {
    fn drop(&mut self) {
        self.0.seen().in_use = false;
    }
}

struct Writer {
    radio: Radio,
    link: usize,
    port: Option<Port>,
}

impl Transport for Radio {
    fn open(&self) -> BoxFuture<'_, meshcore::Result<Link>> {
        Box::pin(async move {
            {
                let mut seen = self.seen();
                let refused = has(seen.world.refused, seen.opens.len());
                let in_use = seen.in_use;
                seen.opened_in_use |= in_use;
                seen.opens.push((Instant::now(), refused || in_use));
                if refused || in_use {
                    let kind = std::io::ErrorKind::ResourceBusy;
                    return Err(std::io::Error::from(kind).into());
                }
                seen.in_use = true;
            }
            let port = Some(Port(self.clone()));
            sleep(OPENS).await;
            let (link, events) = mpsc::channel(64);
            self.seen().links.push((Instant::now(), false, link));
            Ok(Link {
                info: "radio".into(),
                events,
                writer: Box::new(Writer {
                    radio: self.clone(),
                    link: self.link(),
                    port,
                }),
            })
        })
    }

    fn describe(&self) -> String {
        "radio".into()
    }
}

impl FrameWriter for Writer {
    fn write_frame<'a>(&'a mut self, frame: &'a [u8]) -> BoxFuture<'a, meshcore::Result<()>> {
        Box::pin(async move {
            let (radio, link) = (self.radio.clone(), self.link);
            let begun = (Instant::now(), link, frame[0]);
            radio.seen().frames.push(begun);
            sleep(WRITES).await;
            let reply = {
                let mut seen = radio.seen();
                match frame[0] {
                    1 if has(seen.world.silent, link - 1) => return Ok(()),
                    1 => self_info_frame("Node"),
                    22 if has(seen.world.no_info, link - 1) => return Ok(()),
                    22 => device_info_frame(1),
                    10 if seen.messages_wait => {
                        seen.messages.push(Instant::now());
                        // a private message, its number as the sender's time
                        let number = u32::try_from(seen.messages.len()).unwrap();
                        let time = number.to_le_bytes();
                        [&[7][..], &KEY[..6], &[0xff, 0], &time, b"hi"].concat()
                    }
                    10 => vec![10],
                    _ => vec![12, 0xd4, 0x0d],
                }
            };
            tokio::spawn(async move {
                sleep(REPLIES).await;
                let link = radio.seen().links[link - 1].2.clone();
                let _ = link.try_send(LinkEvent::Frame(reply));
            });
            Ok(())
        })
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let slow = has(self.radio.seen().world.slow, self.link - 1);
            sleep(if slow { CLOSES_SLOWLY } else { CLOSES }).await;
            self.port = None;
        })
    }
}

/// A call and how it went.
#[derive(Debug)]
struct Done {
    call: Call,
    start: Instant,
    end: Instant,
    /// The error it ended with.
    error: Option<Error>,
    given_up: bool,
    /// Whether the client was connected right after it began, and at its end.
    connected: (bool, bool),
    /// The last link that had come up at its start (0: none).
    link: usize,
    /// Whether the port was in use at its end.
    in_use: bool,
}

async fn make(mc: MeshCore, radio: Radio, call: Call) -> Done {
    let (start, link) = (Instant::now(), radio.link());
    let limit = match call {
        Call::ConnectFor(limit) | Call::DisconnectFor(limit) => limit,
        _ => Duration::MAX,
    };
    let mut begun = false;
    let result = match call {
        Call::Connect | Call::ConnectFor(_) => {
            let connect = async { mc.connect().await.map(drop) };
            timeout(limit, connect).await
        }
        Call::Disconnect | Call::DisconnectFor(_) => {
            let mut disconnect = Box::pin(mc.disconnect());
            let done = poll_once(&mut disconnect).await;
            begun = mc.is_connected();
            if done {
                Ok(Ok(()))
            } else {
                timeout(limit, disconnect).await
            }
        }
        Call::Battery => Ok(mc.get_bat().await.map(drop)),
        Call::Held(time, goes_on) => {
            let mut held = Box::pin(mc.get_bat());
            let done = poll_once(&mut held).await;
            sleep(time).await;
            if goes_on && !done {
                Ok(held.await.map(drop))
            } else {
                Ok(Ok(()))
            }
        }
        Call::Drop => {
            radio.drop_link();
            Ok(Ok(()))
        }
        Call::Fetch => {
            mc.start_auto_message_fetching();
            Ok(Ok(()))
        }
        Call::StopFetch => {
            mc.stop_auto_message_fetching();
            Ok(Ok(()))
        }
    };
    let in_use = radio.seen().in_use;
    Done {
        call,
        start,
        end: Instant::now(),
        given_up: result.is_err(),
        error: result.ok().and_then(Result::err),
        connected: (begun, mc.is_connected()),
        link,
        in_use,
    }
}

/// What comes in, and in what world.
#[derive(Debug)]
struct Plan {
    seed: u64,
    auto_reconnect: bool,
    connected: bool,
    fetching: bool,
    calls: Vec<(Duration, Call)>,
    world: World,
}

impl Plan {
    fn new(seed: u64) -> Self {
        let mut random = Random::new(seed);
        // many calls close together, or within some seconds
        let span = [10, 30, 80, 300][random.below(4) as usize];
        let calls = (1..=1 + random.below(6))
            .map(|k| (ms(10 * random.below(span) + k), Call::random(&mut random)))
            .collect();
        Self {
            seed,
            auto_reconnect: random.below(2) == 0,
            connected: random.below(4) > 0,
            fetching: random.below(2) == 0,
            calls,
            world: World::random(&mut random),
        }
    }

    fn client(&self, radio: &Radio) -> MeshCore {
        let options = Options {
            auto_reconnect: self.auto_reconnect,
            default_timeout: Duration::from_secs(1),
            ..Options::default()
        };
        MeshCore::new(radio.clone(), options)
    }

    /// Brings the client to where the plan starts and has the calls come in.
    async fn start(&self, mc: &MeshCore, radio: &Radio) -> Vec<tokio::task::JoinHandle<Done>> {
        if self.connected {
            mc.connect().await.unwrap();
        }
        if self.fetching {
            mc.start_auto_message_fetching();
        }
        let start = Instant::now();
        {
            let mut seen = radio.seen();
            seen.world = self.world;
            seen.messages_wait = true;
        }
        let calls = self.calls.iter().copied().map(|(at, call)| {
            let (mc, radio) = (mc.clone(), radio.clone());
            tokio::spawn(async move {
                sleep_until(start + at).await;
                make(mc, radio, call).await
            })
        });
        calls.collect()
    }
}

/// How a plan went, against the rules.
struct Outcome {
    plan: Plan,
    /// In the order the calls started.
    done: Vec<Done>,
    radio: Radio,
    /// At the end.
    connected: bool,
}

impl Outcome {
    fn rule(&self, holds: bool, rule: &str) {
        let seed = self.plan.seed;
        assert!(
            holds,
            "seed {seed}: {rule}\n{:#?}\n{:#?}",
            self.plan, self.done
        );
    }

    /// Whether a link that came up from `since` to `until` was dropped.
    fn dropped(&self, since: Instant, until: Option<Instant>) -> bool {
        let seen = self.radio.seen();
        let within = |at: Instant| at >= since && until.is_none_or(|until| at <= until);
        seen.links.iter().any(|link| link.1 && within(link.0))
    }

    /// The commands that went out on a link (counted from 1).
    fn commands_on(&self, link: usize) -> Vec<u8> {
        let seen = self.radio.seen();
        let on_it = seen.frames.iter().filter(|frame| frame.1 == link);
        on_it.map(|frame| frame.2).collect()
    }

    /// A session starts with `APP_START` and the device query. Before them may
    /// come a command that had its turn already.
    fn sessions_start_as_they_should(&self) {
        for link in 1..=self.radio.link() {
            let commands = self.commands_on(link);
            let query = commands.iter().position(|&command| command == 22);
            self.rule(
                query.is_none_or(|at| at > 0 && commands[at - 1] == 1),
                "nothing gets between APP_START and the device query",
            );
        }
        for done in &self.done {
            if done.call.connects() && !done.given_up && done.error.is_none() {
                let own = {
                    let links = &self.radio.seen().links;
                    links.iter().rposition(|link| link.0 <= done.end)
                };
                let commands = self.commands_on(1 + own.unwrap());
                self.rule(
                    commands.contains(&22) || self.dropped(done.start, Some(done.end)),
                    "a connect that works has asked for the device info",
                );
            }
        }
    }

    /// The call of `connect` or `disconnect` that came in last counts.
    fn the_last_one_counts(&self) {
        let world = self.plan.world;
        {
            let (in_use, taken) = {
                let seen = self.radio.seen();
                (seen.in_use, seen.opened_in_use)
            };
            self.rule(in_use == self.connected, "a link is up when connected only");
            self.rule(
                !taken || world.slow != 0,
                "a link closes before the next opens",
            );
        }
        let controls = |done: &&Done| done.call.connects() || done.call.disconnects();
        let Some(last) = self.done.iter().rfind(controls) else {
            return;
        };
        let worked = last.error.is_none();
        if last.call.disconnects() || !worked {
            self.rule(!self.connected, "disconnected at the end");
        } else if !last.given_up {
            let dropped = self.dropped(last.start, None);
            let comes_back = self.plan.auto_reconnect && world.refused == 0 && world.slow == 0;
            self.rule(
                self.connected || dropped && !comes_back,
                "connected at the end",
            );
        }
    }

    fn each_call_ends_as_it_should(&self) {
        let world = self.plan.world;
        for done in &self.done {
            // one that came in before it ended, or at that very moment
            let after = |other: &&Done| {
                (other.call.connects() || other.call.disconnects()) && other.start > done.start
            };
            let replaced = self.done.iter().filter(after).any(|o| o.start < done.end);
            let maybe = self.done.iter().filter(after).any(|o| o.start <= done.end);
            if done.call.connects() && !done.given_up {
                let within = |at: &Instant| *at >= done.start && *at <= done.end;
                let refused = {
                    let opens = &self.radio.seen().opens;
                    opens.iter().any(|(at, failed)| *failed && within(at))
                };
                let excuse = refused
                    || world.silent != 0 && matches!(done.error, Some(Error::Timeout))
                    || self.dropped(done.start, Some(done.end));
                match &done.error {
                    None => self.rule(!replaced, "a connect fails when another call replaces it"),
                    Some(error) => {
                        let told = matches!(error, Error::NotConnected | Error::ConnectionLost);
                        self.rule(maybe || excuse, "a connect fails for a reason");
                        self.rule(told || excuse, "a connect replaced tells so");
                        self.rule(
                            maybe || !done.connected.1,
                            "a connect that fails leaves no link",
                        );
                    }
                }
            } else if done.call.disconnects() {
                self.rule(
                    !done.connected.0,
                    "not connected from the start of a disconnect on",
                );
                let free = !done.connected.1 && (!done.in_use || world.slow != 0);
                self.rule(
                    done.given_up || maybe || free,
                    "the link is down when a disconnect returns",
                );
                // the command that has its turn may still wait for the frame
                // of one given up to be written
                let seen = self.radio.seen();
                let on_it = seen.frames.iter().filter(|frame| frame.1 == done.link);
                let late = on_it.clone().filter(|frame| frame.0 > done.start).count();
                let writing = on_it
                    .clone()
                    .any(|frame| frame.0 <= done.start && done.start < frame.0 + WRITES);
                drop(seen);
                self.rule(
                    done.link == 0 || late <= usize::from(writing),
                    "no command goes out after a disconnect",
                );
            }
        }
    }

    /// The events report each connection once up and once gone; returns the
    /// numbers of the messages.
    fn the_reports_fit(&self, events: &mut meshcore::Subscription) -> Vec<usize> {
        let (mut up, mut messages) = (false, Vec::new());
        while let Some(event) = events.try_recv() {
            match event {
                Event::Connected { reconnected, .. } => {
                    self.rule(up == reconnected, "a link is reported up once");
                    up = true;
                }
                Event::Disconnected { .. } => {
                    self.rule(std::mem::take(&mut up), "a link is reported gone once");
                }
                Event::ContactMessage(message) => {
                    self.rule(up, "a message comes while its link is reported up");
                    messages.push(message.sender_timestamp as usize);
                }
                _ => {}
            }
        }
        self.rule(up == self.connected, "the last report is how it is");
        messages
    }

    /// A message the device handed out is lost only with a link that drops or
    /// that a connect replaces.
    fn no_disconnect_loses_a_message(&self, received: &[usize]) {
        let handed_out = self.radio.seen().messages.clone();
        for (number, at) in handed_out.into_iter().enumerate() {
            let on_its_way = |done: &Done| done.start + WRITES >= at && done.start <= at + REPLIES;
            let cut_off = self
                .done
                .iter()
                .any(|done| (done.call.connects() || done.call == Call::Drop) && on_its_way(done));
            self.rule(
                cut_off || received.contains(&(number + 1)),
                "a disconnect waits for a message on its way",
            );
        }
    }

    /// Whether the automatic fetching is on, by the calls in their order.
    fn fetching(&self) -> bool {
        self.done
            .iter()
            .fold(self.plan.fetching, |fetching, done| match done.call {
                Call::Fetch => true,
                Call::StopFetch | Call::Disconnect | Call::DisconnectFor(_) => false,
                _ => fetching,
            })
    }
}

/// The tasks that run now.
fn tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

async fn run(plan: Plan) {
    let radio = Radio::default();
    let mc = plan.client(&radio);
    let mut events = mc.subscribe();
    let mut done = Vec::new();
    for call in plan.start(&mc, &radio).await {
        let end = timeout(Duration::from_secs(60), call).await;
        let end = end.unwrap_or_else(|_| panic!("a call does not end: {plan:#?}"));
        done.push(end.unwrap());
    }
    done.sort_by_key(|done| done.start);
    // until nothing happens any more: a reconnect gives up after 3 s
    radio.seen().messages_wait = false;
    sleep(Duration::from_secs(30)).await;
    let running = tasks();
    let outcome = Outcome {
        plan,
        done,
        connected: mc.is_connected(),
        radio: radio.clone(),
    };
    // two for a link that is up, one for the fetching
    let expected = 2 * usize::from(outcome.connected) + usize::from(outcome.fetching());
    outcome.rule(running == expected, "no task is left over");
    outcome.sessions_start_as_they_should();
    outcome.the_last_one_counts();
    outcome.each_call_ends_as_it_should();
    let received = outcome.the_reports_fit(&mut events);
    outcome.no_disconnect_loses_a_message(&received);

    // and it still works
    radio.seen().world = World::default();
    let connected = mc.connect().await;
    outcome.rule(connected.is_ok(), "the next connect works");
    let fetches = || radio.seen().frames.iter().filter(|f| f.2 == 10).count();
    let before = fetches();
    sleep(ms(500)).await;
    let fetching = fetches() > before;
    outcome.rule(
        fetching == outcome.fetching(),
        "the fetching goes on unless a call stopped it",
    );
    outcome.rule(mc.get_bat().await.is_ok(), "commands work");
}

#[tokio::test(start_paused = true)]
async fn the_rules_hold_in_whatever_order_calls_come_in() {
    for seed in 1..=2000 {
        run(Plan::new(seed)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_dropped_at_any_time_lets_go_of_the_device() {
    for seed in 1..=1000 {
        let plan = Plan::new(seed);
        let radio = Radio::default();
        let mc = plan.client(&radio);
        let mut events = mc.subscribe();
        mc.set_auto_update_contacts(seed % 2 == 0);
        let calls = plan.start(&mc, &radio).await;
        sleep(ms(10 * (seed % 250) + 9)).await;
        for call in &calls {
            call.abort();
        }
        for call in calls {
            let _ = call.await;
        }
        drop(mc);
        let opens = radio.seen().opens.len();
        sleep(Duration::from_secs(10)).await;
        assert!(!radio.seen().in_use, "it kept its link: {plan:#?}");
        assert_eq!(tasks(), 0, "it left tasks: {plan:#?}");
        let opened = radio.seen().opens.len() - opens;
        assert_eq!(opened, 0, "it opened a link: {plan:#?}");
        while events.try_recv().is_some() {}
        let end = timeout(ms(1), events.recv()).await;
        assert!(matches!(end, Ok(None)), "the events go on: {plan:#?}");
    }
}
