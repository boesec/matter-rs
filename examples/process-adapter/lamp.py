#!/usr/bin/env python3
"""Reference adapter for the process adapter protocol of matter-rs, version 1.

It puts one lamp on the bridge. The lamp is this program itself: a state that a Matter
controller switches, kept in a file if one is named, so that it survives a restart.

    lamp.py [STATE_FILE]

matter-rs starts the program (see doc/process-adapter.md):

    [adapters.lamp]
    kind = "process"
    command = "/usr/bin/python3"
    args = ["/opt/matter-rs/lamp.py", "/var/lib/matter-rs-lamp/state"]

The protocol is one JSON object per line: what the program writes to its standard output goes
to the service, what the service writes arrives on its standard input, and its standard error
is the log. The program needs nothing but the Python standard library.
"""

import json
import sys

PROTOCOL = 1
KEY = "lamp"


def send(message):
    """Writes one message. Flushing matters: the service reads lines, not buffers."""
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def log(text):
    """Writes a line to the log of the service."""
    print(text, file=sys.stderr, flush=True)


def load(path):
    """Whether the lamp is on, as the state file says; off without one."""
    if path is None:
        return False
    try:
        with open(path, encoding="ascii") as file:
            return file.read().strip() == "on"
    except OSError:
        return False


def store(path, on):
    if path is None:
        return
    try:
        with open(path, "w", encoding="ascii") as file:
            file.write("on\n" if on else "off\n")
    except OSError as error:
        log(f"the state file cannot be written: {error}")


def main():
    state_file = sys.argv[1] if len(sys.argv) > 1 else None
    on = load(state_file)

    # The greeting comes first and at once: the service waits ten seconds for it.
    send({"type": "hello", "protocol": PROTOCOL})

    # The loop ends when the service closes the input, which it does when it stops.
    for line in sys.stdin:
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if not isinstance(message, dict):
            continue
        kind = message.get("type")

        if kind == "hello":
            if PROTOCOL not in message.get("protocols", []):
                log(f"the service does not speak version {PROTOCOL} of the protocol")
                return 1
            # Announce every device with its current values, then say that this was all.
            send(
                {
                    "type": "device",
                    "key": KEY,
                    "name": "Lamp",
                    "kind": "on-off-light",
                    "values": {"on-off": on},
                }
            )
            send({"type": "ready"})

        elif kind == "command" and message.get("key") == KEY:
            if message.get("command") == "set-on-off":
                on = bool(message.get("on"))
                store(state_file, on)
                log("the lamp is on" if on else "the lamp is off")
                # Report what the lamp does now; for a real device, what it reports itself.
                send({"type": "values", "key": KEY, "values": {"on-off": on}})
            # A command with an id waits for its answer (devices announced with "confirm").
            if "id" in message:
                send({"type": "result", "id": message["id"], "ok": True})

        elif kind == "ping":
            send({"type": "pong", "id": message.get("id")})

        elif kind == "error":
            log(f"the service did not use a message: {message.get('message')}")

        elif kind == "stop":
            break

        # Messages of other types are from a newer service: ignore them.

    return 0


if __name__ == "__main__":
    sys.exit(main())
