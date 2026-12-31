"""The evaluator, its routes and the built-in tools: shell.rs, gitbash.rs, heredoc.rs, fastline.rs,
bashpool.rs, pwshpool.rs, axish-builtins, axish-pypool and runner.rs."""
import msvcrt
import os
import shutil
import threading
import time

from side_by_side import case, lines
from test.harness import held, process_alive, wait_until


# shell.rs

# Blocked programs only ever get `/?`: a build with a broken guard must harm nothing.
lines("shell", "blocklist", [
    "diskpart /?", "echo ok && reg /?", "echo hi | format /?", "CMD=shutdown; $CMD /?",
    "Get-Process | Select-Object -First 1 | ForEach-Object { bcdedit /? }", "for i in 1; do reg /?; done",
    "if true; then shutdown /?; fi", "f() { diskpart /?; }; f", "cat <<'EOF'\nreg = 1\nEOF"])

GIT_BASH_FILES = {"a.txt": "foo\nbar\na|b\nfoo\n", "sub/b.rs": "fn main() {}\n"}
lines("shell", "bash_syntax_and_gnu_tools", [
    "for i in 1 2; do echo $i; done", "if [ -f a.txt ]; then echo y; else echo n; fi", "[ -d sub ] && echo dir",
    "[[ a.txt == *.txt ]] && echo m", "echo $((1+2))", 'x=abc; echo ${x%c} "${#x}"', "cat <<EOF\nn=$((2*3))\nEOF",
    r'grep -n "a|b\|bar" a.txt', "cat a.txt | sort | uniq -c | sort -rn | head -1", "find . -name '*.rs'",
    "cat $(echo a.txt sub/b.rs) | wc -l", "tail -n +3 a.txt", r'''echo "a\(b\)" "it\'s" "p\~q" "a\\b" "~/z"''',
    r'rg -c "main\(" sub/b.rs', r'grep -c "\(foo\|bar\)$" a.txt', "echo *.TXT *.txt /c/x", "ls sub/b.rs . | head -3",
    "ls | grep '^sub$'; echo \"$(ls .)\" | tail -1; ls", "echo título | grep -ci 'T.TULO'",
    "echo título | grep -i 'T.TULO' | sed 's/í/i/'", "grep -A0 -n foo a.txt",
    "echo t > /tmp/axish-tmp-test; cat /tmp/axish-tmp-test; grep -l t /tmp/axish-tmp-*; rm /tmp/axish-tmp-test",
    r"echo -e 'a\tb'", "printf '%s\\n' \"it's\" '$x'", "cat <<'EOF' | wc -c\n" + "x" * 60_000 + "\nEOF",
    "exit 7 | true; (exit 3); exit $?", "$x = 2; Write-Output ($x * 3)"], GIT_BASH_FILES)

lines("shell", "globs", [
    "echo *.md", "echo ./?.txt", "echo sub/*.md", "echo '*.md' \"*.md\"", "echo *.none", "echo .*.md", "echo */*.md",
    "echo [ab].md", "echo {a,b}.md", "ls *.md", "cat *.txt"],
    {"b.md": "x", "a.md": "x", "c.txt": "x", ".hidden.md": "x", "sub/d.md": "x"})

lines("shell", "status_and_dev_null", [
    'ls axish-missing-file 2>NUL; echo "st=$?"', 'echo ok >NUL && echo "st=$?"',
    "echo hidden > /dev/null && ls axish-missing 2>/dev/null; echo done", "cd / && pwd", "cd /c && pwd", "cd C:/ && pwd",
    "cd C:/Windows/../Windows && pwd", "cat /dev/null; wc -c < /dev/null", "ls -d /c/Windows /usr/bin", "pwd", "cd nope; pwd",
    "ls nope1; echo $(ls nope2)"])

lines("shell", "control_flow_and_variables", [
    "cd nope || exit 1; rm a.txt", "cat a.txt; exit 4; echo no", "false; exit; echo no", "(exit 4; echo no); echo $?",
    "exit 2 | cat; echo on", "false && echo a || echo b", "true || echo a && echo b", "X=$(cat nope) || echo failed",
    'X="$(cd sub && cat c.txt)"; cat a.txt; echo $X', "cd sub; echo ${PWD##*/}; cat c.txt",
    "cd sub && cd - >/dev/null && cat a.txt", "cd a b || echo many", "A='x  y'; echo $A; echo \"$A\"",
    "A='*.txt'; echo $A \"$A\"", 'A=; echo $A x$A "$A"y',
    "A=1; cmd //c 'echo %A%'; export A; cmd //c 'echo %A%'", "A=2 cmd //c 'echo %A%'",
    "cat > l <<'E'\na\nb\nE\ncat l | rg b; cat l | rg -c .; rg a < l; rg -n b - < l", "rg one nope.txt a.txt; echo $?",
    "./s.sh hi", "cd sub && ../s.sh up || echo $?", "timeout 5 cat a.txt && sleep 0.01 && echo ok",
    "timeout 0.2 sleep 5; echo $?", "cat <<'E' | wc -l > n; cat n\n$x\n`y`\nE\n",
    "cat > h.txt <<'E'\na 'b' \"$c\"\nE\ncat h.txt"],
    {"a.txt": "one\n", "sub/c.txt": "two\n", "s.sh": '#!/bin/bash\necho "sh $1"\nexit 3\n'}, fresh=True)

lines("shell", "pipes_redirections_negation_and_subshells", [
    "ls axish-nope-xyz |& wc -l", "ls axish-nope-xyz 2>&1 | wc -l", "echo to-err 1>&2", "! false | true", "! true | false",
    'X=parent; cd sub | cat; X=child | cat; exit 7 | cat; echo "$X $?"', "cd sub | cat; cat in.txt | head -n 1",
    "grep a < in.txt > out.txt && echo delta >> out.txt && cat out.txt | findstr a | wc -l",
    "ls axish-nope-xyz &> merged.txt; wc -l < merged.txt", "cmd //c 'echo ext-ok' | findstr ext | wc -l",
    "false | true | false", "echo a > x; echo b > x; cat x", "echo a > no/such/x", "cat < nope", "echo a 2>&1 >x; cat x",
    "echo alpha | cat | wc -l", "cat in.txt | cat > copy.txt", "cp in.txt b.txt && mv b.txt c.txt && rm in.txt; ls",
    "mkdir -p d/e/f && touch d/e/f/g && rm -r d; ls", "rm nope", "rm -f nope", "rm sub", "mkdir sub", "touch in.txt; cat in.txt",
    "rmdir sub; ls", "echo x | tee t.txt", "cp -r sub sub2; ls", "mv nope x", "cp nope x"],
    {"sub": None, "in.txt": "alpha\nbeta\ngamma\n"}, fresh=True)


@case("shell")
def redirected_write_errors_are_reported(s):
    s.write("locked.txt", "")
    with open(s.path("locked.txt"), "r+b") as f:
        msvcrt.locking(f.fileno(), msvcrt.LK_NBLCK, 0x7FFFFFFF)
        for command in ["echo hello > locked.txt", "echo hello >> locked.txt", "cd missing 2> locked.txt",
                        "cd missing 2>> locked.txt", "python -c 'import sys; sys.stdout.write(\"hello\")' > locked.txt",
                        "python -c 'import sys; sys.stderr.write(\"hello\")' 2>> locked.txt"]:
            s.exec(command)
            s.cli(["--no-daemon", "--raw", "-c", command])
        f.seek(0)
        msvcrt.locking(f.fileno(), msvcrt.LK_UNLCK, 0x7FFFFFFF)


lines("shell", "file_search_output_is_sorted", [
    "fd -t f .", "rg needle .", "rg -l needle .", "rg -c needle .", "rg --files .", "fd", "fd alpha", "fd -e txt", "find .",
    "ls", "grep -r needle ."], {f"{name}.txt": "needle\n" for name in ("zeta", "alpha", "middle")})

lines("shell", "binary_grep_stdin", [
    "cat data | grep match", "cat data | grep -v nomatch", "grep match data", "rg match data", "cat data | rg match"],
    {"data": b"match\nzero\0tail\n"})


@case("shell")
def pipeline_preserves_neighbor_and_unblocks_builtins(s):
    s.write("large.dat", b"x" * 1_000_000)
    for command in ["timeout 0.2 python -c 'import time; time.sleep(3)' | python -c 'import time; time.sleep(.5); print(\"neighbor\")'",
                    "timeout 0.2 python -c 'import time; time.sleep(3)' | cat", "cat large.dat | python -c 'pass'"]:
        s.timed("time", 3, lambda: s.exec(command))


@case("shell")
def pipeline_timeout_and_cancellation(s):
    s.timed("timeout", 3, lambda: s.exec("sleep 5 | cat", timeout_ms=250))
    s.timed("local timeout", 3, lambda: s.cli(["--no-daemon", "-c", "sleep 5 | cat"], env={"AXISH_TIMEOUT_MS": "250"}))
    # The parent exits while its grandchild keeps the stdout of the pipeline open.
    printed = s.timed("grandchild", 5, lambda: s.mcp.call("exec", cwd=s.dir, timeout_ms=8000, command=(
        "python -c 'import subprocess,sys; p=subprocess.Popen([sys.executable, \"-c\", \"import time; time.sleep(30)\"], "
        "stdout=sys.stdout, stderr=sys.stderr); print(p.pid,flush=True)' | cat")))[0]
    s.record("the grandchild ended", wait_until(2, lambda: not process_alive(int(printed.split()[0]))))
    call = s.start("exec", command="sleep 9 | cat", cwd=s.dir)
    time.sleep(0.3)
    s.mcp.send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": call}})
    s.timed("cancelled", 3, lambda: s.exec("echo after"))


@case("shell", tree=False)
def early_exit_and_large_streams(s):
    s.write("big.log", "INFO 2026-01-01T00:00:00Z worker=1 payload=0123456789abcdef0123456789\n" * 250 * 1024)
    s.timed("head", 3, lambda: s.exec("cat big.log | head -n 5"))
    s.exec("grep worker=1 < big.log | head -n 5")
    s.exec("cat big.log | wc -l > count.txt; cat count.txt")
    s.exec("rg worker=1 big.log | head -3; rg -c worker=1 big.log; tail -n 1 big.log")
    s.write("payload.txt", "0123456789abcdef\n" * 8192)
    s.exec("cat payload.txt | wc -l")
    s.exec("cat payload.txt | cat")
    s.exec("cat payload.txt | cat", raw=True)
    s.cli(["--raw", "-c", "cat payload.txt | cat"])
    s.cli(["--no-daemon", "--raw", "-c", "cat payload.txt"])


@case("shell")
def explicit_shells(s):
    s.write("setup env.bat", "@echo off\r\nset GREETING=hello world\r\n")
    for shell, command in [
            ("cmd", "set VAR=1 && echo %VAR%"), ("cmd", 'call "setup env.bat" && echo "%GREETING%"'),
            ("cmd", "echo alpha | findstr alpha"), ("cmd", "dir /b & exit 5"), ("cmd", "echo a\necho b"),
            ("pwsh", "'alpha','beta' | Where-Object { $_ -eq 'beta' }"), ("pwsh", "exit 3"), ("pwsh", "Write-Error x"),
            ("powershell", "$PSVersionTable.PSVersion.Major"), ("bash", "echo $BASH_VERSINFO; echo ${x:-d}"),
            ("bash", "exit 6"), ("bash", "echo out; sleep 0.3; echo err >&2"), ("auto", "echo $((2+3))"),
            # Guards come before any shell, with the quotes of that shell.
            *((shell, "diskpart /?") for shell in ("bash", "pwsh", "powershell", "cmd")),
            *((shell, "echo <<'EOF'\ndiskpart /?\nEOF") for shell in ("bash", "pwsh", "powershell", "cmd")),
            ("cmd", "echo ' & diskpart /? '"), ("bash", r"printf $'a\' ' ; diskpart /? # '"),
            ("bash", "printf $'a\\' <<\"true\" ' # '\ndiskpart /?\ntrue")]:
        s.exec(command, shell=shell)
        s.exec(command + "\n", label=f"job {shell} {command!r}", shell=shell, background=True, wait_ms=8000)
    s.quiet_job(action="kill", id="all")


@case("shell", env={"PATH": r"C:\axish-nowhere"})
def missing_shells_fail_fast(s):
    for shell in ("pwsh", "powershell", "cmd", "bash", "auto"):
        s.exec("echo hi", shell=shell)
        s.exec("echo hi", label=f"job {shell}", shell=shell, background=True, wait_ms=4000)
    for flags in ([], ["--no-daemon"]):
        s.cli([*flags, "-Command", "$x = 1; $x"])
        s.cli([*flags, "-c", "Get-Date | % { $_ }"])
        s.cli([*flags, "-c", "axish-no-such-tool a b"])


@case("shell", own=True, config={"default_shell": "cmd"})
def pwsh_command_skips_the_default_shell_and_the_trailing_ampersand(s):
    s.cli(["-Command", "$v = 'from pwsh'; $v"])
    s.cli(["-Command", "Get-Date &"], env={"PATH": r"C:\axish-nowhere"})
    s.cli(["-c", "echo %OS%"])


@case("shell", own=True, config={"allowed_directories": ["C:\\axish-allowed-only"]})
def other_folders_are_refused(s):
    for shell in ("auto", "bash", "pwsh", "powershell", "cmd"):
        s.exec("echo ok", shell=shell)
    s.call("search", pattern="x", cwd=s.dir)
    s.exec("echo ok", background=True)


@case("shell", own=True)
def allowed_folder_and_its_neighbours(s):
    s.write("in/x.txt", "x\n")
    s.write("in/sub/z.txt", "z\n")
    s.write("in-other/y.txt", "y\n")
    s.cli(["config", "set", "allowed_directories", s.path("in")])
    for shell in ("auto", "bash", "pwsh", "powershell", "cmd"):
        s.exec("cd ..", shell=shell, cwd=s.path("in"))
    for command in ("echo ok", "cat x.txt", "cd .. && cat in-other/y.txt", "cat ../in-other/y.txt", "(cd ..; ls)", "cd /c; ls",
                    "if true; then cd ..; pwd; fi", "Set-Location ..", "echo hi | cat &"):
        s.exec(command, cwd=s.path("in"))
        s.cli(["--no-daemon", "-c", command], cwd=s.path("in"))
    for command in ("cd ..; pwd", "echo hi | cat", "if true; then cd ..; pwd; fi", "Set-Location ..",
                    'cd .. && cd in && python -c "print(1)"'):
        s.exec(command, background=True, wait_ms=4000, cwd=s.path("in"))
    for command in ("echo a; echo b", "echo hi | cat", "if true; then cd ..; pwd; fi", "Set-Location ..",
                    'cd .. && cd in && python -c "print(1)"'):
        s.exec(command, tty=True, cwd=s.path("in"))
    s.exec('cd sub && python -c "print(\'bg-ok\')"', background=True, wait_ms=8000, cwd=s.path("in"))
    s.exec('cd sub && python -c "print(\'tty-ok\')"', tty=True, cwd=s.path("in"))
    s.exec("echo ok", cwd=s.path("in-other"))
    s.exec("echo ok", cwd=s.path("in", "missing"))
    s.call("search", pattern="y", path="../in-other", cwd=s.path("in"))


@case("shell")
def a_command_gets_the_environment_and_the_path_of_its_caller(s):
    s.write("bin/axishlab.cmd", "@echo found\r\n")
    path = s.path("bin") + ";" + next(value for name, value in s.box.env.items() if name.upper() == "PATH")
    s.exec("axishlab; cmd //c 'echo %AXISH_CALLER_ONLY%'", env={"PATH": path})
    for flags in ([], ["--no-daemon"]):
        s.cli([*flags, "-c", "axishlab; cmd //c 'echo %AXISH_CALLER_ONLY%'"], env={"PATH": path})
        s.cli([*flags, "-c", "axishlab; echo \"[$AXISH_CALLER_ONLY]\""], env={"AXISH_CALLER_ONLY": "mine"})
    s.exec("$env:AXISH_CALLER_ONLY; $env:axish_caller_only", shell="pwsh", env={"AXISH_CALLER_ONLY": "x y"})


# gitbash.rs, heredoc.rs, core/heredoc.rs

lines("route", "powershell_is_told_apart_from_bash", [
    "Get-ChildItem | Where-Object { $_.Length -gt 1 } | % Name", "$x = 5; Write-Output $x",
    "$files = Get-ChildItem *.txt; foreach ($f in $files) { $f.Name }", "if (Test-Path x) { 'y' }",
    '& "C:\\Windows\\System32\\cmd.exe" /c echo hi', "[Math]::Round(2.5)", "'a;b' -split ';'", "ls | % { $_.Name }",
    "@{a=1} | ConvertTo-Json", "$h = @'\ntext\n'@; $h", "while read -r l; do echo \"$l\"; done < f",
    "for ((i=0;i<3;i++)); do echo $i; done", "cat <<'EOF'\nGet-Item x | % { $_ }\nEOF",
    "python - <<'EOF'\nx = 1\nif (x):\n  y = {1: 2}\n  print(y)\nEOF", "echo 'Get-Item $_ fix'",
    "x=a; case $x in a) echo 1;; esac", "true && for i in 1; do :; done", "f() { echo hi; }; f",
    "for i in 1; do echo \"\\$o=@(\\$_)\"; done"], {"f": "l1\nl2\n", "a.txt": "abc"})

lines("route", "lines_for_the_evaluator_and_for_bash", [
    "x=5; echo ${x}", 'echo "${x:-a}"', "cat a | sort | uniq -c", "grep -P 'x' a", "grep a\\.b c", 'echo "$(echo x) \\( y"',
    "cat < /dev/stdin", "sed 's/a/b/' c", "find . -newer a", "wc -l $(echo a c)", "x=$(sort a); echo $x", "(cd sub && sort s)",
    "/usr/bin/find . -empty | sort", "cd sub && rg -n 'a${b}' | head -5", "python -c 'print(1)' && echo built",
    'cat a > b.txt; echo "st=$?"', 'echo "$(echo HEAD)"', "timeout /t 0", "find . -name '*.rs'", "echo 'costs $5' \\$1",
    'cd sub && grep -rn "a\\|b" --include=*.rs . | cut -c1-120 | head -5', "sed -n '1,2p;3p' a", 'rg "fn \\(" sub',
    r"echo 'a\\b' '\(' \(", 'echo "~/x"', r'''echo 'it'\''s' "$x"''', "echo $SHLVL$0", "echo a; echo b & wait",
    "ls -la | head -1 | cut -c1-5", "echo a\\ b 'c d'", "echo \"a\nb\"", "echo $'x\\ty'", "echo `echo tick`", "echo ~+ | wc -w",
    "echo a#b #c", "echo \\\n joined", "true;false;echo $?", "a=1 b=2; echo $a$b", "unset PATH_X; echo ${PATH_X-unset}"],
    {"a": "x\nb\nx\n", "c": "a.b\naxb\n", "sub/s": "2\n1\n", "sub/x.rs": "fn (a) b\na${b}\n"}, fresh=True)

lines("route", "heredocs", [
    "cat <<'E'\na $x\nE", "cd x && python - <<'E' 2>&1 | head -3\nprint('<<A')\nE\necho k", "cat > f <<-E; ls\n\ta\n\tE\n",
    "cat <<A && cat <<\"B\"\n1\nA\n`2`\nB\n", "cat 2>&1 <<'E'\nE\n", "# it's\ncat <<'E'\nE\n", "cat <<E\n[$NOPE]\nE\n",
    "cat <<<word", "cat <<'E'\nno end", "echo a | cat <<'E'\nx\nE\n", "cat <<'A' <<'B'\nA\nB\n",
    "echo \"$(cat <<'E'\nx\nE\n)\"", "echo $((1<<2))", "echo 'a << b'", "cat << EOF\nbody\nEOF", "cat <<\\EOF\n$(body)\nEOF",
    "cat <<- \t'END_1'\n\t\tone\n\tEND_1", "cat <<-\"E O F\"|cat\n\tx\n\tE O F", "cat <<''\nx\n\n", "cat <<'EOF\nx\nEOF",
    "cat <<EOF-bar\nx\nEOF-bar", "cat <<'EOF'\r\nl1\r\nEOF\r\n", "cat <<'EOF'\nline1\n\tEOF\nEOF", "cat <<'EOF'\nEOF\necho next",
    "cat <<EOF\na\\$b \\`c\\` \\\\d\nEOF"], {"x": None}, fresh=True)

# fastline.rs

FAST_FILES = {
    "a.py": "def a\nimport b\ndef c\r\n  def d", "b.py": "x\n" * 700,
    "src/c.py": "from os import x\nfrom os import y\nfrom re import z\n", "src/D.py": "from abc\nFrom _a\n",
    "src/deep dir": None, "tool.exe": "",
    "src/n.txt": "10 b\n9 a\n -2 c\n1.50 d\n1.5 e\n-0 f\n1,000 g\nabc\n\n007 h\n+3 i\n.5 j\n10 B\n10 _\né\nz\nE\n",
    "p.json": r'{"name":"x","o":{"k":true,"n":null,"s":"a\nb \u00e9"},"v":1.50,"name":"y"}'}
MANY_FILES = {**{f"many/a_rather_long_file_name_{i:04}.rs": "l\n" * (i % 7 + 1) for i in range(900)},
              **{f"s/{i}": "l\n" for i in range(3500)}}
lines("fast", "answered_without_a_process", [
    "echo ok", "echo  a   'b  c' \"d\" e=f; echo; echo -x", "echo $((1+2*3)) $(( (7 - 10) / 2 )) $((-7 % 3)) x$((2+2))y",
    "for i in 1 2 3 4 5; do echo $i; done", 'for f in a b; do echo "<$f>" $f.txt; basename x/$f; done; echo $((3*3))',
    "test -f a.py && echo yes || echo no; basename a/b/c; dirname a/b/c", "test -f nope && echo yes || echo no",
    "test -d src && test -e src/c.py && echo both", "[ -f src ] || echo folder", "false || true && echo z", "true && false",
    "test a = b; test a != b && echo ne; test -n ''",
    "basename a/b/; basename a; dirname a; dirname a//b//; basename ..; dirname ./x", "find . -name '*.py' | sort",
    "find . -name '*.py' | xargs wc -l | sort -rn | head -5", "find . -name '*.py' | xargs wc -l",
    "find . -name a.py | xargs wc -l", "find . -type f | sort | head -n 3", "find src -name '*.txt' | wc -l",
    "rg -o '^from [a-z]+' src -N -I | sort | uniq -c | sort -rn | head", "rg -o 'zzz' src -N -I | sort | uniq -c",
    "rg -o 'from|import' src -N -I | sort", "rg -o -w -i 'from' . -I | sort | uniq -c",
    "rg -o 'def\\s*' . -N -I | sort | uniq -c", "rg -o 'import\\s+\\w+$' . | sort", "rg -o 'x*' src -I -N | sort | uniq -c",
    "rg -o '[0-9]+$' . -n | sort", "rg -c from src | sort", "awk '/def /{n++} END{print n}' a.py",
    "awk '/nothing/{n++} END{print n}' a.py", "awk '/x/ {count++} END {print count}' b.py", "jq -r .name p.json",
    "jq -r .o.s p.json", "jq .o.k p.json", "jq -c .o.n p.json", "jq -r .missing.deeper p.json",
    *(f"cat src/n.txt | sort {options} | uniq -c" for options in ("", "-r", "-n", "-rn", "-n -r"))], FAST_FILES)
lines("fast", "left_to_the_next_routes", [
    "echo -n x", "test -e tool && echo found", r"echo 'a\tb'", "echo *.py", "echo $((010+1))", "echo $((1/0))",
    "echo $((2**3))", "echo $((x+1))", "for i in {1..3}; do echo $i; done", "for i in 1; do echo $j; done", "x=1; echo ok",
    "echo a > f", "echo a 2>/dev/null", "basename /a/b", "test -f /dev/null", "cat a.py | sort", "find nope -name x | sort",
    "find . -name '*.nope' -delete", "find . | xargs wc -l", "rg -n def . | head", "rg nope nope_dir | sort", "sort a.py",
    "awk '{print $1}' a.py", "awk '/d.f/{n++} END{print n}' a.py", "jq . p.json", "jq .v p.json", "jq -r .name.x p.json",
    "jq -r .name nope.json", "(echo a)", "true || done", "true || fi", "echo a; done", "echo ok\r",
    "awk '/=a/{n++} END{print n}' a.py", "for i in 1; do echo $i; done | sort", "echo a # b"], FAST_FILES)


@case("fast", tree=False)
def xargs_cuts_long_lists_like_git_bash(s):
    for name, content in MANY_FILES.items():
        s.write(name, content)
    for command in ["find many -type f | xargs wc -l", "find many -type f | xargs wc -l | sort -rn | head",
                    "find s -type f | xargs wc -l | sort -rn | head"]:
        s.exec(command, max_output_lines=2000, max_output_bytes=200_000)
    for pad in range(0, 48, 6):  # the size of the environment moves the cut
        s.exec("find many -type f | xargs wc -l | sort | uniq -c", env={"AXISH_PAD": "p" * pad})


# bashpool.rs, pwshpool.rs, axish-pypool

@case("pool")
def waiting_bash_takes_the_folder_and_environment_of_its_call(s):
    for name in ("first dir", "second é"):
        s.write(name, None)
    script = 's=$SECONDS; echo "$WHO|$(basename "$PWD")|$(basename "$OLDPWD")|$s"; cat; echo "[$__s$__d]"; exit 3'
    for who, folder in [("one", "first dir")] * 3 + [("one", "second é")] * 3 + [("two", "first dir")] * 3:
        s.exec(script, env={"WHO": who, "OLDPWD": s.path("first dir")}, cwd=s.path(folder))
        time.sleep(0.15)
    os.rmdir(s.path("second é"))  # not kept locked


PWSH_SCRIPTS = [
    "'é ü 漢'; (Get-Location).Path; [Environment]::CurrentDirectory",
    "Get-ChildItem . | Measure-Object | % Count; $Error.Count; $?", "[pscustomobject]@{a=1}; Write-Host h; Write-Warning w; 'z'",
    "Get-Item nope", "Get-Item nope; 'after'", "$x=1\nGet-Item nope", "Write-Error x", "1/0", "throw 'boom'", "nosuchcommand",
    "'a'; exit 7", "cmd /c exit 3", "cmd /c 'echo %CD%& echo e 1>&2& sort'",
    "[Console]::IsInputRedirected; Get-Command Get-Date | % Source", "Get-Item (", "using namespace System.Text\n1",
    "'x' # comment", "function f { Get-Item nope }; f; 'n'; f", "$ErrorActionPreference='Stop'; Get-Item nope; 'x'",
    "Set-StrictMode -Version Latest; $nope", "cd C:; (Get-Location).Path; cd ..; (Get-Location).Path",
    "Get-Process -Id $PID | % ProcessName; $host.Name; $PSCommandPath; $input; $args", "Get-Date -Format yyyy; exit",
    "1..3 | ForEach-Object { $_ * 2 }; Get-ChildItem C:\\Windows | Select-Object -First 2 | Format-Table Name"]


@case("pwsh", rows=True)
def pwsh_scripts_cold(s):
    for script in PWSH_SCRIPTS:
        s.cli(["--no-daemon", "--raw", "-Command", script])


@case("pwsh", rows=True)
def pwsh_scripts_in_a_waiting_process(s):
    s.exec("1", shell="pwsh")
    for script in PWSH_SCRIPTS:
        time.sleep(0.6)  # the next one gets ready
        s.exec(script, shell="pwsh")


PYTHON_FILES = {"localmod.py": "X = 41\n", "sub/side.py": "Z = 3\n", "in.txt": "typed\nmore\n", "sub/main.py":
                "import sys, side, os\nprint(side.Z, __name__, os.path.basename(__file__), sys.argv[1:])\n"}
lines("pool", "python_warm_and_cold", [
    'python -c "import localmod; print(localmod.X)"', "python sub/main.py a 'b c'",
    "echo 'import sys; print(sys.argv, sys.stdin.read())' | python -", "python - x < localmod.py; echo $?",
    "python -I -c \"import sys; print(sys.flags.isolated, '' in sys.path)\"", 'python -c "print(input())" < in.txt',
    "python -c \"import threading as t, time\nt.Thread(target=lambda: (time.sleep(.2), print('late'))).start()\"",
    "python -c \"import atexit; atexit.register(print, 'bye'); print('hi')\"",
    "python -c \"import subprocess; subprocess.run(['cmd', '/c', 'echo child'])\"", 'python -c "import sys; sys.exit(3)"',
    'python -c "1/0"', "python -c \"import os; open('ran.txt', 'a').write('x'); os._exit(4)\"; cat ran.txt",
    "python -c \"import sys; print('out'); print('err', file=sys.stderr); sys.exit('last words')\"", "python -m json.tool nope",
    "python --version | wc -l", "python nope.py", "python -c 'def f('", 'python -u -B -c "print(1)"', "python -X utf8 -c 'print(2)'",
    "python -c \"print('é ü 漢')\"", "python3 -c 'print(3)'", "echo 'print(4)' | python", "python -c 'print(input())' < NUL",
    "python -c \"import sys; print(sys.stdin.isatty(), sys.stdout.encoding, sys.argv)\" a b",
    "echo alpha | python -c 'import sys; print(sys.stdin.read().strip())'",
    "python -c 'raise SystemExit'; echo $?",
    "python -c 'import time; time.sleep(.1)' && python -c 'print(\"twice\")' | python -c 'print(input())'"],
    PYTHON_FILES, fresh=True)


@case("pool")
def python_streams_and_limits(s):
    s.exec("python -c 'pass'")
    time.sleep(0.5)
    s.timed("slow", 5, lambda: s.exec("python -c \"import time; print('partial', flush=True); time.sleep(30)\"", timeout_ms=1500))
    time.sleep(0.5)
    s.timed("stalled", 4, lambda: s.exec("sleep 9 | python -c 'import sys; sys.stdin.read()'", timeout_ms=350))
    time.sleep(0.5)
    s.write("big.bin", b"0123456789abcdef\n" * 4096 * 32)
    count = "python -c 'import sys, hashlib; d=sys.stdin.buffer.read(); print(len(d), hashlib.sha256(d).hexdigest())'"
    s.exec(count + " < big.bin")
    s.exec("cat big.bin | " + count)
    s.cli(["--no-daemon", "-c", count + " < big.bin"])
    time.sleep(0.5)
    s.timed("early exit", 5, lambda: s.exec("cat big.bin big.bin big.bin big.bin | python -c 'print(input())'"))
    # The first line arrives before the end of the input.
    s.exec("(echo first; while [ ! -f got ]; do sleep 0.05; done; echo second) | python -c \"import sys\na = input()\n"
           "open('got', 'w').write(a)\nprint(a, input())\"", timeout_ms=9000)
    s.exec("echo kept | python -c 'import sys; print(sys.stdin.read())'", env={"PYTHONOPTIMIZE": "1"})
    s.write("lib/modx.py", "V = 9\n")
    s.exec("python -c 'import modx; print(modx.V)'", env={"PYTHONPATH": s.path("lib")})
    shutil.rmtree(s.path("lib", "__pycache__"), ignore_errors=True)


@case("pool")
def python_timeout_kills_the_grandchild(s):
    s.timed("time", 6, lambda: s.exec(
        "python -u -c \"import subprocess, sys, time; p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)']); "
        "open('pid', 'w').write(str(p.pid)); time.sleep(60)\"", timeout_ms=2500))
    with open(s.path("pid")) as f:
        pid = int(f.read())
    s.record("it ended", wait_until(2, lambda: not process_alive(pid)))
    os.remove(s.path("pid"))


@case("pool", own=True)
def shims_run_the_built_in_tools(s):
    # A `python.exe` shim of 0.7.0 that finds no daemon starts itself with `--daemon`, which is again the
    # shim, and so on without end. So the daemon runs before any shim, or no shim runs.
    s.box.run(["daemon", "start"])
    if s.box.run(["daemon", "status"])[0] != 0:
        s.record("daemon", "not running: the shims were not tried")
        return
    s.write("a.txt", "needle\n")
    folder = os.path.join(s.box.root, "shim")
    os.makedirs(folder)
    for name in ("rg.exe", "python.exe"):
        shutil.copyfile(s.exe, os.path.join(folder, name))
    rg, python = os.path.join(folder, "rg.exe"), os.path.join(folder, "python.exe")
    path = folder + ";" + next(value for name, value in s.box.env.items() if name.upper() == "PATH")
    for args in (["needle"], ["-c", "needle", "a.txt"], ["nothing"], ["--no-such-flag"], ["--json", "needle", "a.txt"][:1] + ["-l", "needle"]):
        s.cli(args, label=f"rg {args}", exe=rg, env={"PATH": path})
    for args in (["-c", "print(1)"], ["-c", "import sys; sys.exit(5)"], ["-c", "1/0"], ["nope.py"]):
        s.cli(args, label=f"python {args}", exe=python, env={"PATH": path})
    s.cli(["-c", "rg needle; python -c 'print(2)'"], env={"PATH": path})


# axish-builtins: fs.rs, rg.rs, text.rs

COUNT_FILES = {"empty.txt": "", "single_no_nl.txt": "hello world", "single_nl.txt": "hello world\n", "bom.txt": "\ufeffa b\n",
               "crlf.txt": "one\r\ntwo\r\nthree\r\n", "multi.txt": "l1\nl2\nl3\nl4\nl5", "nl.txt": "\n", "nl2.txt": "\n\n",
               "odd.txt": b"alpha\xc2\xa0beta\xe3\x80\x80gamma a\xffb a \xff b \xc2 \xe3\x80 \xf0\x90\x80 end\x0b\x0cx",
               "boundary.txt": b"a" * 65535 + "\u00a0b".encode() + b"c" * 65531 + "\u3000d".encode() + b" " * 65530 + b"\xf0\x90\x80 e",
               "big.txt": "".join(f"row-{i:05} alpha beta gamma delta epsilon\n" for i in range(5000))}
lines("tools", "head_tail_and_wc", [
    *(f"{tool} {name}.txt" for tool in ("head", "tail", "wc") for name in ("empty", "single_no_nl", "single_nl", "crlf", "multi", "nl", "nl2")),
    *(f"{tool} -n {n} {name}.txt" for tool in ("head", "tail") for n in (0, 1, 2, 3, 100) for name in ("single_nl", "crlf", "multi", "nl2")),
    *(f"cat {name}.txt | {tool}" for tool in ("head -n 2", "tail -n 2", "tail -n 0", "wc", "wc -", "head -n 2 -") for name in ("crlf", "multi", "nl2")),
    "head -n 0 single_nl.txt multi.txt", "head -n 0 missing.txt", "wc -c crlf.txt", "wc -l crlf.txt", "wc -w crlf.txt",
    "wc -lc single_nl.txt crlf.txt", "wc odd.txt boundary.txt bom.txt", "cat boundary.txt | wc", "head -n 3 big.txt",
    "tail -n 2 big.txt", "wc big.txt", "head -2 multi.txt", "tail -2 multi.txt", "head -n 1 multi.txt crlf.txt missing.txt",
    # Flags of the real tools.
    "tail -n +3 multi.txt", "head -c 5 multi.txt", "wc -m multi.txt", "head -n -2 multi.txt", "wc -L multi.txt", "cat -n multi.txt",
    "cat -A crlf.txt", "ls -1 | head -2", "ls -a | head -3", "stat -c %s multi.txt", "seq 3", "tac multi.txt", "rev multi.txt",
    "sort -u multi.txt", "tr a-z A-Z < multi.txt", "nl multi.txt", "diff multi.txt crlf.txt", "cmp multi.txt crlf.txt",
    "md5sum multi.txt", "which cmd", "type echo", "true", "false", "sleep 0", "date +%Y | wc -c", "realpath --relative-to=. big.txt"],
    COUNT_FILES)


@case("tools")
def locked_files_name_their_holder(s):
    for name in ("ok1.txt", "ok2.txt"):
        s.write(name, f"{name} 1\n2\n3\n")
    s.write("locked.txt", "secret\n")
    with held(s.path("locked.txt")):
        for command in ["cat locked.txt", "head -n 1 ok1.txt missing.txt locked.txt ok2.txt",
                        "tail -n 1 ok1.txt missing.txt locked.txt ok2.txt", "wc -l ok1.txt missing.txt locked.txt ok2.txt",
                        "rm locked.txt", "mv locked.txt x", "cp locked.txt x", "echo a > locked.txt", "rg secret", "grep secret locked.txt",
                        "sed -n 1p locked.txt"]:
            s.exec(command)
            s.cli(["--no-daemon", "--raw", "-c", command])


# Only names that a build must refuse, and `rm` without -r or -f: a wrong build deletes nothing that exists.
lines("tools", "rm_refuses_roots_and_the_current_folder", [f"cd sub/deep && rm {flags}{name}; ls" for flags in ("",) for name in (
    "''", "/", "\\\\", "/c", "/c/", "C:/", "C:", ".", "./", "..", "x/..", "../")] + [
    "cd sub && rm -r .", "cd sub && rm -rf ./", "cd sub && rm -r ../sub/deep/..", "rm ./a", "rm a", "rm sub/deep/b", "rm -r sub/", "rm .git",
    "rm ..a", "rm -rf nothing"], {"a": "1", "..a": "1", "sub/deep/b": "2", ".git": "x"}, fresh=True)

RG_FILES = {".git/HEAD": "", ".gitignore": "ignored.txt\n", "ignored.txt": "ação ignored_match\n",
            "a.txt": "primeira linha\nsegunda ação importante\nterceira linha sem match\n", "sub/b.txt": "coração bate aqui\noutra linha\n",
            "hit.txt": "hit\nmiss\nhit\n", ".hidden/h.txt": "hit hidden\n", "crlf.txt": "hit\r\nmiss\r\n", "u16.txt": "hit wide\n".encode("utf-16"),
            "bin.dat": b"hit\0\nhit\n", "long.txt": "x" * 3000 + "hit\n", "dir with space/-dash.md": "hit-dash\n"}
lines("tools", "rg", [
    "rg -n 'ação|coração' .", "rg -n inexistente_xyz_123 .", "rg -c hit hit.txt", "rg -l hit hit.txt", "rg -q hit hit.txt", "rg hit",
    "rg hit .", "rg -c hit", "rg -l hit", "rg --files", "rg --files --hidden", "rg --no-ignore ação", "rg -uu hit", 
    "rg -i HIT", "rg -S HIT", "rg -S hit", "rg -w hit", "rg -v linha a.txt", "rg -o 'h.t'", "rg -A1 miss", "rg -B1 miss", "rg -C1 miss hit.txt",
    "rg -m1 hit", "rg -F 'h.t'", "rg -e hit -e linha", "rg -g '*.txt' hit", "rg -g '!sub' linha", "rg -t md hit", "rg -T txt hit",
    "rg --type-list | head -3", "rg -n --no-heading hit", "rg -H hit hit.txt", "rg -I hit", "rg -N hit hit.txt",
    "rg --json hit hit.txt | head -1", "rg --stats hit hit.txt | wc -l",
    "rg 'h(' ", 
    "rg -a hit bin.dat", "rg hit bin.dat", "rg --sort path -l hit", "rg hit nope", "rg hit nope hit.txt", "rg", "rg -- -dash", "rg '^$'",
    "rg '\\bhit\\b' -c", "rg -x hit", "rg 'li.ha$' a.txt", "echo hit | rg hit", "echo hit | rg -v hit", "rg --version | wc -l", "rg -s HIT",
    "rg hit hit.txt crlf.txt", "rg -E utf-16 hit u16.txt", "rg --crlf 'hit$' crlf.txt",
    "fd", "fd -H", "fd hit",
    "fd -e md", "fd -t d", "fd -d 1", "fd -a hit", "fd '^h.*t$'", "fd -g '*.txt'", "fd -I", "fd nope", "rg -0 -l hit hit.txt | od -c"], RG_FILES)
# Flags that only the real rg knows: it searches with threads and prints the files in any order.
lines("tools", "rg_of_the_path", [
    "rg -P '(?<=h)it'", "rg -r X hit", "rg -L hit", "rg --count-matches hit", "rg -M 20 hit", "rg --vimgrep hit", "rg --trim hit",
    "rg --glob-case-insensitive -g '*.TXT' -l hit", "rg --heading hit", "rg --column hit", "rg -U 'hit\\nmiss'", "rg --max-depth 1 linha",
    "rg --files-without-match hit", "rg --iglob '*.TXT' -l hit", "rg -.l hit", "rg -g '*.{md,txt}' -l hit", "rg -uuu hit"], RG_FILES,
    unordered=True)

TEXT_FILES = {"a.txt": "foo\nbar\na|b\nx+y\nfoo_bar foo\n", "crlf.txt": "foo\r\nbar\r\n", "src/b.rs": "fn a() {}\nlet b;\nlet c;\nfn d() {}",
              "src/deep/c.rs": "fn e() {}\n", "src/n.md": "fn\n", "bin.dat": "foo\0\n", "f": "x\na1\n", "empty": "", "first/a.txt": "needle text line\n",
              "second/b.bin": b"needle\0binary\n", "ctx.txt": "l1\r\nhit one\r\nl3\r\nl4\r\nl5\r\nhit two hit\r\nl7\r\n",
              "late.bin": b"prefix\nneedle\0rest\nneedle again\n"}
lines("tools", "grep_sed_and_cut", [
    r"grep -n 'foo\|a|b' a.txt", r"grep -nE '^(foo|x\+y)$' a.txt", "grep x+y a.txt crlf.txt", "grep -n 'foo$' crlf.txt",
    "grep -c fn a.txt src/b.rs", "grep -on 'o[^ ]*r' a.txt", "grep -w foo a.txt", "grep -A1 -n fn src/b.rs", "grep -rn '--include=*.rs' fn src",
    "grep -rl --exclude-dir=deep fn", "grep -rn bar a.txt", "grep zzz a.txt", "grep foo nope crlf.txt", "sed -n '4p;1,2p' a.txt",
    "sed -n '3,$p' src/b.rs", "sed -n 4,2p a.txt", "sed -n 2p crlf.txt", "cut -c2-3 a.txt", "cut -c2- crlf.txt", "printf 'a\\nb' | grep -n b",
    "grep foo bin.dat", "grep foo src", "grep -P x f", r"grep '\(a\)\1' f", r"grep '\d' f", "grep -E 'a**' f", r"grep -o 'foo\|foobar' a.txt",
    "grep -L x f", "grep -A0 x f", "grep -n", "sed s/a/b/ f", "sed -n /x/p f", "cut -d: -f1 f", "cut -c1,3 f", "grep -r needle first second",
    "cat ctx.txt | grep -n -B1 -A1 hit", "cat ctx.txt | grep -on -m2 hit", "cat ctx.txt | grep -Hc hit", "cat ctx.txt | grep -l hit",
    "grep -n -B1 -A1 hit ctx.txt a.txt", "cat late.bin | grep needle", "grep needle late.bin", "grep -rq needle first; echo $?", "grep -c '' empty",
    "grep -v foo a.txt", "grep -i FOO a.txt", "grep -s foo nope", "grep -x foo a.txt", "grep -h foo a.txt crlf.txt", "grep -q foo a.txt && echo y",
    "sed -n '$p' a.txt", "sed -n 1,3p a.txt crlf.txt", "sed 2d a.txt", "sed -E 's/(o+)/<\\1>/g' a.txt", "sed '1i top' a.txt", "sed -n '2{p;q}' a.txt",
    "cut -b1-2 a.txt", "cut -c-2 a.txt", "awk '{print NR\": \"$1}' a.txt", "awk -F'|' '{print $2}' a.txt", "egrep 'foo|bar' a.txt", "fgrep 'a|b' a.txt"],
    TEXT_FILES)
lines("tools", "sed_in_place", ["sed -i 1p f; cat f", "sed -i s/x/y/ f && cat f", "sed -i.bak s/x/y/ f; ls"], {"f": "x\na1\n"}, fresh=True)


# `grep -rq` on many files is not here: 0.7.0 sometimes answers 1 when there is a match.
@case("tools", tree=False)
def wide_trees_stop_early(s):
    for folder in range(40):
        for name in range(50):
            s.write(f"d{folder:03}/f{name:03}.txt", f"needle line in d{folder:03}/f{name:03}\n")
    for command in ["rg needle . | head -n 2", "rg --files . | head -n 2", "grep -r needle . | head -n 2", "fd -t f . | head -n 2",
                    "find . -type f | head -2", "rg needle | wc -l", "rg -c needle | tail -1",
                    "rg --files | wc -l", "grep -rc needle . | wc -l", "find . -name 'f00*' | wc -l"]:
        s.timed("time", 5, lambda: s.exec(command))
    s.call("search", pattern="needle", cwd=s.dir)
    s.call("search", pattern="d039/f049", cwd=s.dir)
    s.call("search", mode="files", cwd=s.dir)
    s.call("search", mode="count", pattern="needle", cwd=s.dir)


# walk_cache.rs, tree_index.rs, file_cache.rs: an answer from memory is the answer of the disk.

def searches(s, when):
    """Often enough for lists, contents and the index to be kept."""
    for turn in range(3):
        for arguments in (dict(mode="files"), dict(pattern="token"), dict(pattern="token", hidden=True), dict(mode="count", pattern="token")):
            s.call("search", label=f"{when} {turn} {arguments}", cwd=s.path("repo", "src"), **arguments)
        time.sleep(0.06)
    s.exec("rg -l token; grep -rl token .; find . -type f; cat a.txt | head -1", label=f"{when} commands", cwd=s.path("repo", "src"))


@case("cache", own=True)
def every_change_shows_in_the_next_answer(s):
    for name, content in {"repo/.git/info/exclude": "", "repo/.git/HEAD": "ref", "repo/src/a.txt": "token a\n", "repo/src/sub/b.txt": "token b\n"}.items():
        s.write(name, content)
    src, repo = s.path("repo", "src"), s.path("repo")
    searches(s, "start")
    s.write("repo/src/a.txt", "nothing\n")
    searches(s, "content")
    s.write("repo/src/a.txt", "token a again\n")
    s.write("repo/src/c.txt", "token c\n")
    searches(s, "create")
    os.rename(os.path.join(src, "c.txt"), os.path.join(src, "d.txt"))
    searches(s, "rename")
    s.write("repo/src/tmp", "token renamed over\n")
    os.replace(os.path.join(src, "tmp"), os.path.join(src, "d.txt"))
    searches(s, "rename over")
    os.remove(os.path.join(src, "d.txt"))
    searches(s, "delete")
    s.write("repo/.gitignore", "a.txt\n")
    searches(s, "ignore file above")
    s.write("repo/.gitignore", "")
    s.write("repo/.git/info/exclude", "sub\n")
    searches(s, "rules of the repository")
    s.write("repo/.git/info/exclude", "")
    s.write(".ignore", "b.txt\n")
    searches(s, "ignore file outside")
    os.rename(repo, s.path("old"))
    s.write("repo/.git/HEAD", "")
    s.write("repo/src/new.txt", "token new\n")
    s.write("repo/src/a.txt", "")
    searches(s, "another folder at the same path")
    s.write("repo/.git/token.txt", "token in git\n")
    s.write("repo/src/.env", "token hidden\n")
    searches(s, "hidden files")


@case("cache", own=True)
def an_ignore_file_written_through_an_open_handle(s):
    for name, content in {"repo/.git/HEAD": "", "repo/src/a.txt": "token\n", "repo/src/.gitignore": "z.txt\n"}.items():
        s.write(name, content)
    with open(s.path("repo", "src", ".gitignore"), "r+b", buffering=0) as rules:
        searches(s, "before")
        rules.write(b"a.txt\n")  # the same length: NTFS reports nothing
        searches(s, "after")


@case("cache", own=True)
def a_locked_ignore_file_does_not_stall(s):
    s.write("repo/.git/HEAD", "")
    s.write("repo/src/a.txt", "token\n")
    s.write("repo/src/.gitignore", "*.bak\n")
    with held(s.path("repo", "src", ".gitignore"), access=0x40000000):
        s.timed("time", 4, lambda: searches(s, "locked"))
    searches(s, "free")


@case("cache", own=True, tree=False)
def edits_during_searches(s):
    for number in range(96):
        s.write(f"repo/src/f{number:02}.rs", "needle_here\n" if number == 0 else "no match\n")
    s.write("repo/.git/HEAD", "")
    for turn in range(1, 25):
        if turn % 8 == 0:
            for number in range(96):
                s.write(f"repo/src/f{number:02}.rs", "needle_here\n" if number == turn else "bulk\n")
        else:
            s.write(f"repo/src/f{turn - 1:02}.rs", "edited away\n")
            s.write(f"repo/src/f{turn:02}.rs", "needle_here\n")
        s.call("search", label=f"turn {turn}", pattern="needle_here", cwd=s.path("repo", "src"))
        s.exec("rg -c needle_here; grep -rn needle_here .", label=f"turn {turn} commands", cwd=s.path("repo"))


# runner.rs

@case("run")
def batch_files_get_their_arguments_without_injection(s):
    s.write("ação & espaço/fake_npm.cmd", "@echo off\r\n" + "".join(f"echo A{i}=%{i}\r\n" for i in range(1, 6)))
    s.write("ação & espaço/code.cmd", "@exit /b 9\r\n")
    folder = s.path("ação & espaço")
    for arguments in ["'a & b' '100% ok' 'say \"hi\"' 'a\"&echo INJECTED_MARKER&\"' '%COMSPEC%'", "'a^b|c<d>e(f)g!h' 'k=v;x,y' '' 'foo bar\\' '%%'",
                      "'foo\\%COMSPEC%' '\"%COMSPEC%&echo PWNED\"' '\"\"%' '%\"foo'", "plain --version", "'line1\nline2'", "$'a\\rb'"]:
        for flags in ([], ["--no-daemon"]):
            s.cli([*flags, "--raw", "-c", "./fake_npm.cmd " + arguments], cwd=folder)
        s.exec("./fake_npm.cmd " + arguments, cwd=folder)
    s.exec("./code.cmd; echo $?", cwd=folder)
    s.exec("fake_npm x", cwd=folder)


@case("run")
def programs_are_found_again_after_changes_of_the_path(s):
    for number in (1, 2):
        s.write(f"dir{number}/cachetool.cmd", f"@echo tool {number}\r\n")
    base = next(value for name, value in s.box.env.items() if name.upper() == "PATH")
    both = {"PATH": f"{s.path('dir1')};{s.path('dir2')};{base}"}
    for step in ("first", "cached"):
        s.exec("cachetool", label=step, env=both)
    s.exec("cachetool", label="other path", env={"PATH": f"{s.path('dir2')};{base}"})
    os.remove(s.path("dir1", "cachetool.cmd"))
    s.exec("cachetool", label="deleted", env=both)
    os.remove(s.path("dir2", "cachetool.cmd"))
    s.exec("cachetool", label="gone", env=both)
    s.write("dir1/cachetool.cmd", "@echo back\r\n")
    time.sleep(1.1)
    s.exec("cachetool", label="back", env=both)
    s.write("dir2/tool.axx", "")
    s.exec("tool", label="PATHEXT", env={**both, "PATHEXT": ".AXX;.CMD"})
    # A copy of axish and a folder of shims never run in place of the real tool.
    shutil.copyfile(s.exe, s.path("dir1", "hostname.exe"))
    s.write("dir2/.axish-shim-dir", "")
    s.write("dir2/hostname.exe", "not a program")
    s.exec("hostname | wc -l", env=both)
    s.exec(f"{s.path('dir1', 'cachetool.cmd').replace(os.sep, '/')}", label="full path")
    s.exec("./dir1/nope.exe; ./dir2/hostname.exe")
    os.remove(s.path("dir1", "hostname.exe"))
    try:
        os.symlink(r"C:\Windows\System32\cmd.exe", s.path("dir1", "axishlinktool.exe"))
    except OSError:
        return
    s.exec("axishlinktool //c echo linked", env=both)
    os.remove(s.path("dir1", "axishlinktool.exe"))


@case("run")
def outputs_stay_apart_and_in_order(s):
    for command in ["cmd //c 'echo out-only& echo err 1>&2'", "echo hello-piped | findstr hello", "cmd //c 'exit 300'; echo $?",
                    "python -c \"import sys\nfor i in range(3): print('o', i, flush=True); print('e', i, file=sys.stderr, flush=True)\""]:
        s.exec(command)
        for flags in (["--raw"], ["--no-daemon", "--raw"], ["--no-daemon"]):
            s.cli([*flags, "-c", command])
    s.cli(["--raw", "-c", "python -c \"import sys; sys.stdout.write('x' * 5_000_000); sys.stderr.write('y' * 300_000)\" | wc -c"])
    s.cli(["-c", "-"], input=b"echo from stdin\r\necho two\r\n")
    s.cli(["-c", "-"], input="\ufeffecho bom".encode())
    s.cli(["-c", "-"], input=b"  \n")
    s.cli(["-Command", "-"], input=b"$v = 4\r\n$v * 2\r\n")
    s.cli(["-c", "cat"], input=b"stdin of the caller\n")


@case("run", own=True)
def many_calls_at_the_same_time(s):
    calls = {number: s.start("exec", command=f"echo worker-{number}", cwd=s.dir) for number in range(8)}
    calls |= {number: s.start("exec", command=f"python -c \"print('py-{number}')\"", cwd=s.dir) for number in range(8, 14)}
    calls |= {number: s.start("exec", command=f"for i in {number}; do echo b$i | sort; done", cwd=s.dir) for number in range(14, 18)}
    for number, call in calls.items():
        s.answer(call, f"call {number}")

    # And as many clients.
    answers = {}

    def client(number):
        code, out, err = s.box.run(["-c", f"echo client-{number}; exit {number}"])
        answers[number] = [code, out, err]
    threads = [threading.Thread(target=client, args=(number,)) for number in range(8)]
    [thread.start() for thread in threads]
    [thread.join() for thread in threads]
    s.record("clients", {str(number): answers[number] for number in sorted(answers)})
