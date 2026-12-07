#!/usr/bin/env python3
"""Kill a Cloud Run instance, let it scale to zero, then time the next start.

Each cycle waits until /exitnow returns 200 "exiting", waits 2 seconds, then
times how long GET / takes to return 200 "ok". A cycle's progress stays on one
line. The finished sample, including the running p50, p95, and p99, stays.

The probe must hit the same service that was just exited. A warm instance
answers immediately and is not a startup measurement.

Usage:
  ./exit-and-check.py CYCLES
  ./exit-and-check.py CYCLES https://memprobe-rust-gen1-223907404811.us-central1.run.app
"""

import math
import sys
import time

import niquests

DEFAULT_BASE = "https://memprobe-rust-gen2-vpc-223907404811.us-central1.run.app"
EXIT_PAUSE = 5
EXIT_TIMEOUT = 20
CHECK_TIMEOUT = 5
RETRY_PAUSE = 0.01


def get(url, timeout):
    try:
        return niquests.get(url, timeout=timeout)
    except niquests.exceptions.RequestException as exc:
        return exc


def describe(response):
    if isinstance(response, BaseException):
        return type(response).__name__
    text = "".join(response.text.split())
    if len(text) > 60:
        text = text[:60] + "..."
    if text:
        return f"{response.status_code} {text}"
    return str(response.status_code)


def accepted(response, body):
    text = getattr(response, "text", None)
    return getattr(response, "status_code", None) == 200 and text is not None and "".join(text.split()) == body


class Line:
    def __init__(self):
        self.width = 0

    def write(self, text, done=False):
        pad = max(0, self.width - len(text))
        print(text + (" " * pad), end="\n" if done else "\r", flush=True)
        self.width = 0 if done else len(text)


def percentile(values, percent):
    # Smallest sample at or above this fraction of the run.
    rank = max(1, math.ceil(percent / 100 * len(values)))
    return values[rank - 1]


def main(argv):
    if len(argv) < 2 or not argv[1].isdigit() or int(argv[1]) < 1:
        print(f"usage: {argv[0]} CYCLES [BASE_URL]", file=sys.stderr)
        return 1

    cycles = int(argv[1])
    base = (argv[2] if len(argv) > 2 else DEFAULT_BASE).rstrip("/")
    exit_url = f"{base}/exitnow"
    check_url = f"{base}/"

    print(f"service: {base}")
    print(f"cycles:  {cycles}")
    print(f"sample: exitnow, wait {EXIT_PAUSE}s, time until GET / returns ok")
    print()

    samples = []
    line = Line()
    for n in range(1, cycles + 1):
        exit_retries = 0
        while True:
            line.write(f"cycle {n}/{cycles} exit request retry={exit_retries}")
            response = get(exit_url, EXIT_TIMEOUT)
            if accepted(response, "exiting"):
                line.write(f"cycle {n}/{cycles} exit {describe(response)} exit_retries={exit_retries}")
                break
            exit_retries += 1
            line.write(f"cycle {n}/{cycles} exit {describe(response)} retry={exit_retries}")
            time.sleep(RETRY_PAUSE)

        line.write(f"cycle {n}/{cycles} waiting {EXIT_PAUSE}s")
        time.sleep(EXIT_PAUSE)

        start = time.perf_counter()
        retries = 0
        while True:
            elapsed = time.perf_counter() - start
            line.write(f"cycle {n}/{cycles} check request {elapsed:.3f}s retry={retries}")
            response = get(check_url, CHECK_TIMEOUT)
            elapsed = time.perf_counter() - start
            if accepted(response, "ok"):
                samples.append(elapsed)
                ordered = sorted(samples)
                line.write(
                    f"cycle {n}/{cycles} check {describe(response)} {elapsed:.3f}s "
                    f"exit_retries={exit_retries} retries={retries} "
                    f"p50={percentile(ordered, 50):.3f}s "
                    f"p95={percentile(ordered, 95):.3f}s "
                    f"p99={percentile(ordered, 99):.3f}s",
                    done=True,
                )
                break
            retries += 1
            line.write(f"cycle {n}/{cycles} check {describe(response)} {elapsed:.3f}s retry={retries}")
            time.sleep(RETRY_PAUSE)

    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
