# What every test program starts with: its scratch directory (the first argument), a count of
# its runs, its process id, and the messages of the protocol as small functions.
import json
import os
import sys
import threading
import time

DIR = sys.argv[1]
LOCK = threading.Lock()


def path(name):
    return os.path.join(DIR, name)


def put(name, text):
    with open(path(name + ".tmp"), "w") as file:
        file.write(text)
    os.replace(path(name + ".tmp"), path(name))


def note(text):
    with open(path("notes"), "a") as file:
        file.write(text + "\n")


def count_run():
    try:
        with open(path("runs")) as file:
            runs = int(file.read())
    except (OSError, ValueError):
        runs = 0
    put("runs", str(runs + 1))
    return runs + 1


RUN = count_run()
put("pid", str(os.getpid()))


def send(message):
    with LOCK:
        sys.stdout.write(json.dumps(message) + "\n")
        sys.stdout.flush()


def raw(text):
    with LOCK:
        sys.stdout.write(text)
        sys.stdout.flush()


def recv():
    line = sys.stdin.readline()
    return json.loads(line) if line else None


def hello(protocol=1):
    send({"type": "hello", "protocol": protocol})


def lamp(key="lamp", **more):
    message = {
        "type": "device",
        "key": key,
        "name": key,
        "kind": "on-off-light",
        "values": {"on-off": False},
    }
    message.update(more)
    send(message)


def serve(on_command=None):
    """Answers pings, notes commands and errors, and ends when asked to or at the end of input."""
    while True:
        message = recv()
        if message is None or message.get("type") == "stop":
            sys.exit(0)
        kind = message.get("type")
        if kind == "ping":
            send({"type": "pong", "id": message["id"]})
        elif kind == "error":
            note("error: " + message["message"])
        elif kind == "command":
            note("command: " + json.dumps(message, sort_keys=True))
            if on_command:
                on_command(message)


def sleep_forever():
    while True:
        time.sleep(3600)
