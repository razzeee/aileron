"""Time a fixed synthetic document through a permission-checked Aileron daemon.

The benchmark app must already have permission for language.summarize. Prewarm
measures a cold start only if the assigned model is not already in the pool.
The JSON report contains timings and counts, never answer or reasoning text.
"""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import time

from check_daemon import rpc, success


def positive(value):
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("must be positive")
    return number


def timed_generation(address, session, prompt, options):
    started = time.perf_counter()
    first_reasoning = None
    first_answer = None
    answer = []

    def observe(reply):
        nonlocal first_reasoning, first_answer
        event = reply.get("parameters", {}).get("event", {})
        if not event.get("text"):
            return
        if event["kind"] == "reasoning" and first_reasoning is None:
            first_reasoning = time.perf_counter() - started
        if event["kind"] == "answer":
            if first_answer is None:
                first_answer = time.perf_counter() - started
            answer.append(event["text"])

    replies = rpc(address, "aileron.Inference.StreamResponse", {
        "session_id": session,
        "input_json": json.dumps([{"type": "input_text", "text": prompt}]),
        "media_paths": [],
        "options": options,
    }, more=True, on_response=observe)
    elapsed = time.perf_counter() - started
    event = success(replies)["event"]
    if event["kind"] != "completed":
        raise ValueError("missing completed event")
    return {
        "seconds": elapsed,
        "first_answer_seconds": first_answer,
        "first_reasoning_seconds": first_reasoning,
        "answer_mentions_tuesday": "tuesday" in "".join(answer).casefold(),
        "finish_reason": event.get("finish_reason"),
        "usage": event.get("usage"),
    }


@contextmanager
def benchmark_session(args):
    session = success(rpc(args.socket, "aileron.Inference.CreateSession", {
        "app_id": args.app_id, "use_case": "language.summarize", "instructions": "Be concise.",
    }))
    try:
        yield session
    finally:
        success(rpc(args.socket, "aileron.Inference.EndSession", {"session_id": session["session_id"]}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", type=Path, required=True)
    parser.add_argument("--app-id", default="org.aileron.Benchmark")
    parser.add_argument("--repeat", type=positive, default=3)
    parser.add_argument("--document-lines", type=positive, default=180,
                        help="number of copies of the synthetic sentence")
    parser.add_argument("--tokens", type=positive, default=512)
    parser.add_argument("--include-reasoning", action="store_true")
    parser.add_argument("--reuse-session", action="store_true",
                        help="allow prompt-prefix reuse between repetitions")
    args = parser.parse_args()
    if args.tokens > 2**32 - 1:
        parser.error("--tokens must fit in an unsigned 32-bit integer")

    prompt = "The office library opens on Monday and stays closed on Tuesdays. " * args.document_lines
    prompt += " What day is it closed?"
    options = {"maximum_response_tokens": args.tokens, "temperature": 0.0}
    if args.include_reasoning:
        options["include_reasoning"] = True
    with benchmark_session(args) as session:
        session_id = session["session_id"]
        started = time.perf_counter()
        success(rpc(args.socket, "aileron.Inference.Prewarm", {"session_id": session_id}))
        prewarm = time.perf_counter() - started
        runs = []
        report = {
            "profile": session["profile_id"], "document_lines": args.document_lines,
            "max_tokens": args.tokens, "include_reasoning": args.include_reasoning,
            "prewarm_seconds": prewarm, "reuse_session": args.reuse_session, "runs": runs,
        }
        try:
            runs.append(timed_generation(args.socket, session_id, prompt, options))
            for _ in range(1, args.repeat):
                if args.reuse_session:
                    runs.append(timed_generation(args.socket, session_id, prompt, options))
                else:
                    with benchmark_session(args) as fresh:
                        runs.append(timed_generation(args.socket, fresh["session_id"], prompt, options))
        finally:
            # A failed repetition must not discard earlier measurements.
            print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
