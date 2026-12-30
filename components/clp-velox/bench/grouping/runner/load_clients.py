#!/usr/bin/env python3
"""Keeps many queries open at once in processes of our client. Started by load.py, in a container.

Usage: load_clients.py --processes <n> [--shared] --open <n> --log <file> -- <command of a client...>

`clp-aggregate --stdin` answers one query after the other, so each open query needs a process with connections of its own.
With --shared, the command is ../load-client, which runs all queries that it gets at the same time over the same
connections. Its lines begin with the number of the query. If fewer than all queries may be open, the rest wait here.
Prints JSON lines: the state of the clients, and after the line with the queries on stdin one line per query. Nothing is
parsed or written while queries run. Ends when stdin does.
"""
import argparse
import json
import os
import resource
import selectors
import signal
import subprocess
import sys
import time
from collections import deque

CONTAINER = "mapbench-load-clients"


def raw() -> float:
    return time.clock_gettime(time.CLOCK_MONOTONIC_RAW)


class Client:
    def __init__(self, number: int, command: list[str], log):
        self.number, self.queries, self.rest = number, set(), b""
        self.process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log,
                                        env=os.environ | {"LOAD_CLIENT": str(number)})
        self.out = self.process.stdout.fileno()

    def read(self) -> tuple[list[bytes], bool]:
        """The complete lines, and whether the client has ended."""
        part = os.read(self.out, 1 << 20)
        if b"\n" not in part:
            self.rest += part
            return [], not part
        *lines, rest = (self.rest + part).split(b"\n")
        self.rest = rest
        return lines, False

    def write(self, text: bytes) -> None:
        try:
            self.process.stdin.write(text)
            self.process.stdin.flush()
        except BrokenPipeError:
            pass  # its end is noticed at its output


def say(value) -> None:
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--processes", type=int, required=True)
    parser.add_argument("--open", type=int, required=True, help="how many queries may be open at once")
    parser.add_argument("--shared", action="store_true")
    parser.add_argument("--log", required=True)
    parser.add_argument("--starting", type=int, default=32, help="how many processes may connect at the same time")
    parser.add_argument("--start-seconds", type=float, default=180)
    parser.add_argument("command", nargs="+")
    args = parser.parse_args()
    hard = resource.getrlimit(resource.RLIMIT_NOFILE)[1]
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    selector, log = selectors.DefaultSelector(), open(args.log, "ab")
    begin, clients, starting, ready, broken = raw(), [], set(), [], []
    while len(ready) + len(broken) < args.processes and raw() < begin + args.start_seconds:
        while len(clients) < args.processes and len(starting) < args.starting:
            client = Client(len(clients), args.command, log)
            clients.append(client)
            starting.add(client.number)
            selector.register(client.out, selectors.EVENT_READ, client)
        for key, _ in selector.select(1):
            lines, has_ended = key.data.read()
            if not lines and not has_ended:
                continue
            starting.discard(key.data.number)
            if lines and json.loads(lines[0])["status"] == "ready":
                ready.append(key.data)
            else:
                broken.append((lines[0] if lines else b"").decode(errors="replace")[:500])
                selector.unregister(key.data.out)
    say({"processes": args.processes, "ready": len(ready), "broken": len(broken), "reasons": sorted(set(broken))[:5],
         "seconds": raw() - begin})

    request = sys.stdin.readline()
    if request:
        request = json.loads(request)
        waiting = deque(enumerate(q.encode() for q in request["queries"]))
        records = [{"number": i, "client": None, "handed_over": None, "finished": None, "answer": None, "ended": False}
                   for i in range(len(waiting))]

        def hand_over(client: Client, count: int) -> int:
            """Gives the client up to `count` queries, and returns how many."""
            text, now, before = [], raw(), len(client.queries)
            while waiting and len(text) < count:
                number, line = waiting.popleft()
                text.append((b"%d " % number if args.shared else b"") + line + b"\n")
                client.queries.add(number)
                records[number] |= {"client": client.number, "handed_over": now}
            if text:
                client.write(b"".join(text))
            return len(client.queries) - before

        cpu, start = os.times(), raw()
        share, more = divmod(args.open, max(1, len(ready)))
        num_open = sum(hand_over(client, share + (i < more)) for i, client in enumerate(ready))
        handed_over = raw()
        while num_open and (left := start + request["give_up_seconds"] - raw()) > 0:
            for key, _ in selector.select(min(left, 1)):
                client = key.data
                lines, has_ended = client.read()
                now = raw()
                for line in lines:
                    if not client.queries:
                        continue
                    number = int(line.partition(b" ")[0]) if args.shared else next(iter(client.queries))
                    client.queries.remove(number)
                    records[number] |= {"finished": now, "answer": line.partition(b" ")[2] if args.shared else line}
                    num_open += hand_over(client, 1) - 1
                if has_ended:
                    selector.unregister(client.out)
                    for number in client.queries:
                        records[number] |= {"finished": now, "ended": True}
                    num_open -= len(client.queries)
                    client.queries = set()
        end, used = raw(), os.times()
        say({"start": start, "handed_over": handed_over, "end": end,
             "own_cpu_seconds": used.user + used.system - cpu.user - cpu.system})
        for record in records:
            say(record | {"answer": record["answer"] and record["answer"].decode(errors="replace")})
        sys.stdin.read()  # the caller still measures this container
    for client in clients:
        if client.queries:
            client.process.send_signal(signal.SIGTERM)  # it cancels its jobs
        client.process.stdin.close()
    deadline = raw() + 30
    for client in clients:
        try:
            client.process.wait(max(0.01, deadline - raw()))
        except subprocess.TimeoutExpired:
            client.process.kill()
            client.process.wait()
    children = resource.getrusage(resource.RUSAGE_CHILDREN)
    say({"largest_client_bytes": children.ru_maxrss * 1024, "clients_cpu_seconds": children.ru_utime + children.ru_stime})


if __name__ == "__main__":
    main()
