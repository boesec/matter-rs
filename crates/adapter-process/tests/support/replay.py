# Plays the program's side of a written session: the steps are the second argument, one JSON
# object per line with `from` ("service" or "program") and `message`. What the program sends
# is written as it stands; what the service sends is read and compared. A ping may come at any
# time and is answered; the ping of the session is the first one. The number of steps done goes
# to the file `step`, the outcome to the file `outcome`: `ok`, or what differed.
import json
import os
import sys

DIR = sys.argv[1]
STEPS = [json.loads(line) for line in open(sys.argv[2]) if line.strip()]


def put(name, text):
    with open(os.path.join(DIR, name + ".tmp"), "w") as file:
        file.write(text)
    os.replace(os.path.join(DIR, name + ".tmp"), os.path.join(DIR, name))


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


seen_pings = []


def read():
    """The next message of the service; a ping is answered and remembered."""
    line = sys.stdin.readline()
    if not line:
        return None
    message = json.loads(line)
    if message.get("type") == "ping":
        seen_pings.append(message)
        send({"type": "pong", "id": message["id"]})
    return message


def fail(text):
    put("outcome", text)
    sys.exit(1)


def is_ping(message):
    return message is not None and message.get("type") == "ping"


for index, step in enumerate(STEPS):
    expected = step["message"]
    if step["from"] == "program":
        # The pong of the session was sent when its ping came.
        if expected.get("type") != "pong":
            send(expected)
    elif expected.get("type") == "ping":
        while not seen_pings:
            got = read()
            if not is_ping(got):
                fail("expected the ping, got " + json.dumps(got))
        if seen_pings[0] != expected:
            fail("expected " + json.dumps(expected) + ", got " + json.dumps(seen_pings[0]))
    else:
        got = read()
        while is_ping(got):
            got = read()
        if got != expected:
            fail("expected " + json.dumps(expected) + ", got " + json.dumps(got))
    put("step", str(index + 1))

put("outcome", "ok")
