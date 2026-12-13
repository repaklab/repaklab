"""Tests for shell_guard.py. Run: python .claude/hooks/test_shell_guard.py"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(__file__))
from shell_guard import check  # noqa: E402

BLOCKED = [
    "cat > crates/repak-lab/src/foo.rs <<'EOF'\nfn x() {}\nEOF",
    "cat <<EOF > work/x.py\nprint(1)\nEOF",
    "python - < work/x.py",
    "echo 'print(1)' | python",
    "sed -i 's/a/b/' crates/repak-lab/src/fx2.rs",
    "sed -E -i.bak 's/a/b/' docs/re/host-stack.md",
    "perl -pi -e 's/a/b/' README.md",
    "echo hi > docs/re/x.md",
    "echo hi >> README.md",
    "python work/x.py > crates/out.rs",
    "git show HEAD:README.md | tee CLAUDE.md",
    "python -c \"open('README.md','w').write('x')\"",
    "python -c \"from pathlib import Path; Path('x').write_text('y')\"",
    "Set-Content -Path crates\\a.rs -Value 'x'",
    "'x' | Out-File docs\\a.md",
    "Add-Content README.md 'line'",
]

ALLOWED = [
    "analyzeHeadless.bat proj x -import a.sys > work/ghidra/smoke.log 2>&1",
    "cargo test 2>/dev/null",
    "cargo build > target/build.log 2>&1",
    "git commit -m \"a -> b: fix > compare\"",
    "grep -n \"=>\\|->\" crates/repak-lab/src/fx2.rs",
    "python -c \"import json; print(json.load(open('work/x.json'))['n'])\"",
    "ls -la > /tmp/listing.txt",
    "echo x > C:/Users/someone/AppData/Local/Temp/claude/scratch.txt",
    "curl -L -o D:/Tools/x-dl/x.zip https://example.org/x.zip",
    "Get-Content README.md -TotalCount 5",
    "cmd /c dir > $null",
    "Out-File -FilePath work\\log.txt",
    "target\\debug\\repak-lab-cli.exe fw-info x.hex | Out-File -FilePath \"work\\fwinfo.txt\"",
    "grep -n \"Set-Content\" CLAUDE.md",
    "for i in $(seq 36); do grep -q X work/log && break; sleep 5; done",
]


class Guard(unittest.TestCase):
    def test_blocked(self):
        for c in BLOCKED:
            with self.subTest(c=c):
                self.assertIsNotNone(check(c), c)

    def test_allowed(self):
        for c in ALLOWED:
            with self.subTest(c=c):
                self.assertIsNone(check(c), c)


if __name__ == "__main__":
    unittest.main()
