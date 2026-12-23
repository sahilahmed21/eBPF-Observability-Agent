#!/usr/bin/env python3
"""Example hook for Claude Code: after an edit, tell the agent which recorded test results the edited
file expired. It only adds a sentence to the context; it never blocks or runs anything.

In .claude/settings.json (arguments go to `obs check`; use the --env of the recordings):

  {"hooks": {"PostToolUse": [{"matcher": "Edit|Write", "hooks": [{"type": "command", "timeout": 30,
    "command": "python3 \\"$CLAUDE_PROJECT_DIR\\"/scripts/obs-expired-hook.py --env \\"$CLAUDE_PROJECT_DIR\\"/.venv"}]}]}}

`obs` must be on PATH, or its path in $OBS."""
import json, os, re, shutil, subprocess as sp, sys, tempfile

SHOW = 15


def main():
    event = json.load(sys.stdin)
    edited = os.path.realpath(event["tool_input"]["file_path"])
    git = lambda *args, **env: sp.run(["git", *args], cwd=event["cwd"], env=os.environ | env, check=True, capture_output=True, text=True).stdout.strip()
    top = git("rev-parse", "--show-toplevel")
    path = os.path.relpath(edited, os.path.realpath(top))
    if path.startswith(".."):
        return
    # The files as they are now, as a tree, without touching the real index.
    with tempfile.TemporaryDirectory() as d:
        index = git("rev-parse", "--path-format=absolute", "--git-path", "index")
        if os.path.exists(index):
            shutil.copy(index, d + "/index")
        git("-C", top, "add", "-A", GIT_INDEX_FILE=d + "/index")
        tree = git("write-tree", GIT_INDEX_FILE=d + "/index")
    out = sp.run([os.environ.get("OBS", "obs"), "check", "--tree", tree, *sys.argv[1:]], cwd=top, capture_output=True, text=True)
    if out.returncode > 2:
        sys.exit(out.stderr)  # shown to the user, not to the agent
    # A test that another edit expired before is named with that file, so it is not reported again.
    results = out.stdout.splitlines()
    expired = [m[1] for line in results if (m := re.fullmatch(r"(.*): expired \((.*)\)", line)) and m[2] == path]
    if expired:
        more = f" and {len(expired) - SHOW} more" if len(expired) > SHOW else ""
        text = (f"{path} is an input of {len(expired)} of {len(results)} recorded test results, which no longer hold: "
                f"{', '.join(expired[:SHOW])}{more}. Results of the other tests are not affected by this edit.")
        print(json.dumps({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}}))


if __name__ == "__main__":
    main()
