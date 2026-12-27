"""Feeds device frames through meshcore_py's MessageReader and prints one JSON
line per event, the reference the parity test (tests/parity.rs) compares with:
its type, its payload and those of its attributes that the methods of `Event`
give (`tag()`, `pubkey_prefix()`, `scope()`). Channel log decryption is on, binary requests of every typed kind are
pending, a sensor's push tag is bound as telemetry_subscribe binds it (as
the parity test sends them first), and four scopes are known: #north and
#south by name, #twin-a and #twin-b with the same key of their own.

Regenerate the fixtures after updating meshcore_py:

    python3 -I make_frames.py > frames.hex
    python3 meshcore_py_reader.py <meshcore_py>/src <pycayennelpp source> frames.hex > meshcore_py.jsonl

Both need pycryptodome, which python3 has to find (installed, or for the
second on PYTHONPATH, which -I would leave out). meshcore_py also needs
pycayennelpp, whose source the second argument gives; its serial module is
stubbed (it does without bleak), nothing is opened. Receive times are dropped
(they are the time of the run).
"""
import asyncio
import json
import sys
import types

meshcore_src, cayennelpp_src, frames_path = sys.argv[1:4]
sys.path.insert(0, cayennelpp_src)
sys.path.insert(0, meshcore_src)

# meshcore/__init__.py imports the serial transport; it is never used here.
stub = types.ModuleType("serial_asyncio_fast")
stub.SerialTransport = type("SerialTransport", (), {})
sys.modules["serial_asyncio_fast"] = stub

from meshcore.packets import BinaryReqType  # noqa: E402
from meshcore.reader import MessageReader  # noqa: E402


class Collect:
    def __init__(self):
        self.events = []

    async def dispatch(self, event):
        self.events.append(event)


def default(value):
    if isinstance(value, (bytes, bytearray)):
        return value.hex()
    raise TypeError(repr(value))


def dumps(value):
    return json.dumps(value, default=default, separators=(",", ":"), ensure_ascii=False)


async def main():
    collect = Collect()
    reader = MessageReader(collect)
    reader.decrypt_channels = True
    # binary requests to the node with key 11.., tagged 0xa1000000 + type
    for kind, context in [
        (BinaryReqType.STATUS, {}),
        (BinaryReqType.TELEMETRY, {}),
        (BinaryReqType.MMA, {}),
        (BinaryReqType.ACL, {}),
        (BinaryReqType.NEIGHBOURS, {"pubkey_prefix_length": 4}),
    ]:
        tag = (0xA1000000 + kind.value).to_bytes(4, "little").hex()
        reader.register_binary_request("11" * 6, tag, kind, 3600, context=context)
    # a subscription the sensor granted for an hour, as telemetry_subscribe
    # registers it
    kind = BinaryReqType.PUSHED_TELEMETRY
    tag = (0xA1000000 + kind.value).to_bytes(4, "little").hex()
    reader.register_binary_request("11" * 6, tag, kind, 3600, is_persistent=True)
    # as MeshCore.set_known_scopes(["#north", "south"]) and add_known_scope
    for name in ["#north", "south"]:
        reader.packet_parser.add_known_scope(name)
    for name in ["twin-a", "#twin-b"]:
        reader.packet_parser.add_known_scope(name, bytes(range(16, 32)))
    for line in open(frames_path):
        collect.events.clear()
        await reader.handle_rx(bytearray.fromhex(line.strip()))
        for event in collect.events:
            payload = event.payload
            if isinstance(payload, dict):
                payload = dict(payload)
                payload.pop("recv_time", None)
            line = {"type": event.type.value, "payload": payload}
            attributes = {
                name: event.attributes[name]
                for name in ("tag", "pubkey_prefix", "scope")
                if name in event.attributes
            }
            if attributes:
                line["attributes"] = attributes
            print(dumps(line))
        if not collect.events:
            print(dumps({"type": None}))


asyncio.run(main())
