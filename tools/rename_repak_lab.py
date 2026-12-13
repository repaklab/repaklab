"""One-off rename of the project from pakon-fx35 to Repak Lab (user decision 2026-12-13).

Run from the repo root after `git mv` of the crate folders and firmware hex files:

    python -P tools/rename_repak_lab.py            # rewrite tracked text files
    python -P tools/rename_repak_lab.py --check    # list the bare names left for a hand edit

Names:
    library crate      pakon-fx35 / pakon_fx35  -> repak-lab / repak_lab
    command-line tool  pakon-fx35-cli, binary pakon-fx35 -> repak-lab-cli (package and binary)
    desktop app        pakon-fx35-gui           -> repak-lab-gui, binary repak-lab
    firmware files     pakon-fx35-fw*.hex       -> repak-lab-fw*.hex
    file formats       "pakon-fx35 scan" etc.   -> "repak-lab scan" (readers still accept the old names)

The firmware's compiled-in identity string `pakon-fx35-fw 0.2` is left alone: changing it changes the
committed hex and its digest; it goes with the next firmware rebuild.
"""

import re
import subprocess
import sys

KEEP = "pakon-fx35-fw 0.2"
CLI_CMDS = (
    "list|fw-info|load-firmware|eeprom-backup|probe|init|lamp-test|lamp-off|lamp-check-on|dark-read|"
    "dark-cal|led-cal|scan|frames|dx-diag|dx-decode|kodak-data|stage1-hex|ir|export|render"
)
FORMATS = "scan|roll|edits|frames|export|kodak tables"

RULES = [
    (re.compile(r"pakon-fx35-gui"), "repak-lab-gui"),
    (re.compile(r"pakon-fx35-cli"), "repak-lab-cli"),
    (re.compile(r"pakon-fx35-fw(?! 0\.2)"), "repak-lab-fw"),
    (re.compile(r"pakon_fx35"), "repak_lab"),
    (re.compile(r"crates([/\\]+)pakon-fx35\b"), r"crates\1repak-lab"),
    # The CLI binary as a path (target/debug/pakon-fx35.exe).
    (re.compile(r"((?:debug|release)[/\\]+)pakon-fx35\b"), r"\1repak-lab-cli"),
    # Format names in quotes or a file's leading comment.
    (re.compile(r'(["]|^# )pakon-fx35 (' + FORMATS + r")\b", re.M), r"\1repak-lab \2"),
    (re.compile(r"^pakon-fx35 kodak tables", re.M), "repak-lab kodak tables"),
    # The CLI binary run as a command: `pakon-fx35 scan ...`, `! .../pakon-fx35 ...`, code blocks.
    (re.compile(r"(`|!\s|\$\s|^\s*)pakon-fx35 (" + CLI_CMDS + r")\b", re.M), r"\1repak-lab-cli \2"),
    (re.compile(r'"# pakon-fx35 '), '"# repak-lab '),
    # Everything else is the library crate or the project's short name.
    (BARE := re.compile(r"pakon-fx35(?!-fw 0\.2)"), "repak-lab"),
]


def tracked():
    out = subprocess.run(["git", "ls-files", "-z"], capture_output=True, check=True).stdout
    return [p for p in out.decode().split("\0") if p and p != "tools/rename_repak_lab.py"]


def main():
    check = "--check" in sys.argv
    for path in tracked():
        try:
            with open(path, "rb") as f:
                raw = f.read()
            text = raw.decode("utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        if "pakon-fx35" not in text and "pakon_fx35" not in text:
            continue
        if check:
            for n, line in enumerate(text.splitlines(), 1):
                if BARE.search(line):
                    print(f"{path}:{n}: {line.strip()[:140]}")
            continue
        new = text
        for pat, rep in RULES:
            new = pat.sub(rep, new)
        if new != text:
            with open(path, "wb") as f:
                f.write(new.encode("utf-8"))
            print("rewrote", path)


if __name__ == "__main__":
    main()
