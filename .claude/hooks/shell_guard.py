"""PreToolUse hook for Bash and PowerShell: refuse shell commands that write or edit files in the repo.

The rule (~/.claude/CLAUDE.md, "File edits"): create files with the Write tool and change them with Edit, never
through the shell. Text alone doesn't always hold it, so this enforces it for the main session and every
subagent. Exit code 2 blocks the call and hands the message back to the agent. Adapted from the hook in
D:/Projects/burnout3recomp.

Blocked:
  - heredocs (`<<EOF`, `<<-'X'`) and Python fed through stdin (`python -`, `| python`);
  - in-place editors: `sed -i`, `perl -i` / `-pi`;
  - `python -c` code that opens a file for writing or calls .write(;
  - redirects (`>`, `>>`, `2>`), `tee` and PowerShell Set-Content / Add-Content / Out-File / Clear-Content
    whose target is inside the repo but not under work/ or target/.
Allowed: tool output and logs under work/ and target/, /dev/null, $null, NUL, paths outside the repo (temp,
scratchpad, D:/Tools), and anything inside quotes (commit messages, grep patterns like "->").

Test: python .claude/hooks/test_shell_guard.py
"""
import json
import os
import re
import sys

ROOT = os.path.normcase(os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..")))
OUTPUT_DIRS = ("work", "target")

HEREDOC = re.compile(r"<<-?\s*['\"]?[A-Za-z_]\w*['\"]?")
PY = r"(?:python3?|py)(?:\.exe)?"
PY_STDIN = re.compile(rf"(?:^|[\s;&|(]){PY}\s+-(?=\s|$|<|\|)|\|\s*{PY}\s*(?=$|[|;&)])")
INPLACE = re.compile(r"(?:^|[\s;&|(])(?:sed\s+(?:-\w*\s+)*-[a-zA-Z]*i|perl\s+(?:-\w+\s+)*-\w*i)")
PY_C = re.compile(rf"(?:^|[\s;&|(]){PY}\s+(?:-\w+\s+)*-c\s+(\"(?:[^\"\\]|\\.)*\"|'[^']*')")
PY_C_WRITES = re.compile(r"\.write(?:_text|_bytes)?\(|open\([^)]*['\"][wax]b?\+?['\"]")
QUOTED = re.compile(r"\"(?:[^\"\\`]|[\\`].)*\"|'[^']*'")
REDIRECT = re.compile(r"(?<![<>=-])(?:\d|&)?>{1,2}\s*([^\s;&|<>()]+)")
TEE = re.compile(r"(?:^|[\s|])tee\s+(?:-a\s+)?([^\s;&|<>()]+)")
PS_WRITE = re.compile(r"\b(?:Set-Content|Add-Content|Out-File|Clear-Content)\b(?P<rest>[^;|]*)", re.I)
PS_PATH = re.compile(r"(?:-(?:Literal)?Path|-FilePath)\s+(\S+)|^\s+([^\s-]\S*)", re.I)

MESSAGE = ("Blocked by .claude/hooks/shell_guard.py: no file writes or edits through the shell (heredocs, "
           "`python -`, sed -i, redirects/tee/Set-Content into the repo outside work/ and target/). Create "
           "files with the Write tool and change them with Edit; write scratch scripts with Write under work/ "
           "and run them as files. Program output and logs may go to work/. ({})")


def protected(target):
    """True if a redirect target is a repo file outside the output dirs."""
    t = target.strip("'\"")
    if not t or t.startswith("&") or t.lower() in ("/dev/null", "$null", "nul", "null"):
        return False
    if t.startswith("$") or t.startswith("%"):
        return False                            # a variable: can't tell; let it through
    if re.match(r"^/[a-zA-Z]/", t):            # Git Bash /c/Users/... -> C:/Users/...
        t = t[1] + ":" + t[2:]
    p = os.path.normcase(os.path.abspath(os.path.join(ROOT, t)))
    if not (p == ROOT or p.startswith(ROOT + os.sep)):
        return False                            # outside the repo (temp, scratchpad, D:/Tools)
    rel = os.path.relpath(p, ROOT)
    return not any(rel == d or rel.startswith(d + os.sep) for d in OUTPUT_DIRS)


def check(command):
    """Return the reason a command is blocked, or None."""
    if HEREDOC.search(command):
        return "heredoc"
    if PY_STDIN.search(command):
        return "python through stdin"
    for m in PY_C.finditer(command):
        if PY_C_WRITES.search(m.group(1)):
            return "python -c that writes a file"
    bare = QUOTED.sub("''", command)            # nothing inside quotes counts
    if INPLACE.search(bare):
        return "in-place edit (sed -i / perl -i)"
    for m in REDIRECT.finditer(bare):
        if protected(m.group(1)):
            return f"redirect into {m.group(1)}"
    for m in TEE.finditer(bare):
        if protected(m.group(1)):
            return f"tee into {m.group(1)}"
    for m in PS_WRITE.finditer(command if PS_WRITE.search(bare) else ""):   # a cmdlet name in quotes is text
        pm = PS_PATH.search(m.group("rest"))
        target = (pm.group(1) or pm.group(2)) if pm else ""
        if not target or protected(target):
            return f"PowerShell write to {target or 'an unknown path'}"
    return None


def main():
    try:
        data = json.load(sys.stdin)
    except ValueError:
        return 0
    command = (data.get("tool_input") or {}).get("command") or ""
    why = check(command)
    if why:
        print(MESSAGE.format(why), file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
