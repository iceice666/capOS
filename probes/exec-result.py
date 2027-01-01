#!/usr/bin/env python3
"""Example caller for `capos exec --result`.

It never reads the guest's stdout or stderr as a status. It validates the
versioned result document first and treats a missing, truncated, malformed
or incompatible result as a failure.

Usage:
  python3 probes/exec-result.py CAPOS [CAPOS_EXEC_ARGS...]
  python3 probes/exec-result.py --validate RESULT_FILE CLI_EXIT_STATUS

In wrapper mode the result is written to a fresh temporary file, or to
CAPOS_EXEC_RESULT when that variable names a path the caller wants to keep.
The wrapper returns the command's exit code for a completed command, 3 when
its export was incomplete, and 2 for every refusal, timeout, environment
failure or invalid result.
"""

import json
import os
import subprocess
import sys
import tempfile

VERSION = 1
FIELDS = {"version", "outcome", "exit_code", "error_code", "duration_ms"}
OUTCOMES = ("completed", "denied", "timed_out", "environment_error")
OUTCOME_ERROR_CODES = {
    "denied": "denied",
    "timed_out": "timeout",
    "environment_error": "environment_failed",
}


class InvalidResult(Exception):
    pass


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate field {key!r}")
        result[key] = value
    return result


def parse_result(data):
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise InvalidResult(f"result is not valid UTF-8: {error}") from error
    try:
        obj = json.loads(text, object_pairs_hook=unique_object)
    except ValueError as error:
        raise InvalidResult(f"result is not complete JSON: {error}") from error
    if type(obj) is not dict:
        raise InvalidResult("result is not a JSON object")
    if set(obj) != FIELDS:
        raise InvalidResult("result fields do not match version 1")
    version = obj["version"]
    if type(version) is not int or version != VERSION:
        raise InvalidResult(f"unsupported result version {version!r}")
    outcome = obj["outcome"]
    if type(outcome) is not str or outcome not in OUTCOMES:
        raise InvalidResult(f"unknown outcome {outcome!r}")
    exit_code = obj["exit_code"]
    if exit_code is not None and (
        type(exit_code) is not int or not 0 <= exit_code <= 255
    ):
        raise InvalidResult("exit_code must be null or an integer from 0 to 255")
    error_code = obj["error_code"]
    if error_code is not None and type(error_code) is not str:
        raise InvalidResult("error_code must be null or a string")
    duration_ms = obj["duration_ms"]
    if type(duration_ms) is not int or duration_ms < 0:
        raise InvalidResult("duration_ms must be a non-negative integer")
    return outcome, exit_code, error_code


def check_consistency(outcome, exit_code, error_code, cli_status):
    if type(cli_status) is not int or not 0 <= cli_status <= 255:
        raise InvalidResult("CLI exit status is not an ordinary exit code")
    if outcome == "completed":
        if exit_code is None:
            raise InvalidResult("completed result requires exit_code")
        if error_code is None:
            if cli_status != exit_code:
                raise InvalidResult(
                    f"CLI exit {cli_status} disagrees with completed exit_code {exit_code}"
                )
        elif error_code == "export_incomplete":
            if exit_code != 0 or cli_status != 3:
                raise InvalidResult(
                    "export_incomplete requires exit_code 0 and CLI exit 3"
                )
        else:
            raise InvalidResult(
                f"completed result has incompatible error_code {error_code!r}"
            )
    else:
        if exit_code is not None:
            raise InvalidResult("missing exit_code must be null, not a number")
        expected = OUTCOME_ERROR_CODES[outcome]
        if error_code != expected:
            raise InvalidResult(
                f"{outcome} result requires error_code {expected!r}, not {error_code!r}"
            )
        if cli_status != 2:
            raise InvalidResult(
                f"{outcome} result requires CLI exit 2, not {cli_status}"
            )


def checked_status(data, cli_status):
    outcome, exit_code, error_code = parse_result(data)
    check_consistency(outcome, exit_code, error_code, cli_status)
    if outcome == "completed":
        return 3 if error_code == "export_incomplete" else exit_code
    return 2


def usage():
    print(
        "usage: exec-result.py CAPOS [CAPOS_EXEC_ARGS...]\n"
        "       exec-result.py --validate RESULT_FILE CLI_EXIT_STATUS",
        file=sys.stderr,
    )
    return 2


def run_wrapper(arguments):
    capos = arguments[0]
    kept = os.environ.get("CAPOS_EXEC_RESULT")
    cleanup = False
    if kept:
        result_path = kept
    else:
        handle, result_path = tempfile.mkstemp(
            prefix="capos-exec-result-", suffix=".json"
        )
        os.close(handle)
        cleanup = True
    try:
        try:
            completed = subprocess.run(
                [capos, "exec", "--result", result_path, *arguments[1:]]
            )
        except OSError as error:
            print(f"exec-result.py: cannot run {capos}: {error}", file=sys.stderr)
            return 2
        try:
            with open(result_path, "rb") as file:
                data = file.read()
        except OSError as error:
            print(f"exec-result.py: result missing: {error}", file=sys.stderr)
            return 2
        try:
            return checked_status(data, completed.returncode)
        except InvalidResult as error:
            print(f"exec-result.py: rejected result: {error}", file=sys.stderr)
            return 2
    finally:
        if cleanup:
            try:
                os.unlink(result_path)
            except OSError:
                pass


def main(arguments):
    if not arguments:
        return usage()
    if arguments[0] == "--validate":
        if len(arguments) != 3:
            return usage()
        try:
            cli_status = int(arguments[2], 10)
        except ValueError:
            print("exec-result.py: CLI_EXIT_STATUS must be an integer", file=sys.stderr)
            return 2
        try:
            with open(arguments[1], "rb") as file:
                data = file.read()
        except OSError as error:
            print(f"exec-result.py: result missing: {error}", file=sys.stderr)
            return 2
        try:
            return checked_status(data, cli_status)
        except InvalidResult as error:
            print(f"exec-result.py: rejected result: {error}", file=sys.stderr)
            return 2
    return run_wrapper(arguments)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
