"""Compares axish with the Git Bash of Git for Windows, command by command.

    python bench/git_bash_parity.py target/release/axish.exe [commands.txt]

Without a file it runs the `grep`, `sed` and `cut` cases below in a temporary folder. With a file it
runs each line of it in the current folder: use only commands that read. Prints every command whose
stdout or exit code differs and exits with 1 when there is one. The layout of `ls` and `wc` differs
on purpose.
"""
import os
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

BASH = os.path.join(os.environ["ProgramFiles"], "Git", "bin", "bash.exe")
exe = os.path.abspath(sys.argv[1])
FASTSH = "fastsh" in os.path.basename(exe).lower()  # the same cases against github.com/QwinkleTee/fastsh
d = tempfile.mkdtemp(prefix="axish-parity-")
for folder in ("src/deep", "node_modules/x", ".git"):
    os.makedirs(os.path.join(d, folder))


def w(name, data):
    with open(os.path.join(d, name), "wb") as f:
        f.write(data)


w("a.txt",b"foo\nbar\nstate()\na|b\nx+y\nFOO bar\n  tab\there\nfoo_bar foo\n\n[x] a.b a{2}\nend$ ^top a*b\nfoobar\n"); w("crlf.txt",b"foo\r\nbar\r\nfoo end\r\n"); w("noeol.txt",b"one foo\ntwo foo"); w("empty.txt",b"")
P=[r"'foo'",r"'foo\|bar'",r'"foo\|bar"',r"'a|b'",r"-E 'foo|bar'",r"-E '(fn|let) +[a-z_]+'",r"'^foo'",r"'foo$'",r"'^$'",r"'a*b'",r"'*b'",r"'x+y'",r"'x\+y'",r"'o\{2\}'",r"-E 'o{2}'",r"-E 'a{2}'",r"'a{2}'",r"'[x]'",r"'\[x\]'",r"'[^a-z ]'",r"'[[:upper:]]'",r"'[]x]'",r"'a\.b'",r"-F 'a.b'",r"-F '[x]'",r"'\bfoo\b'",r"'\<foo\>'",r"'\w\+()'",r"'state()'",r"-w foo",r"-w 'foo\|bar'",r"'end$ ^top'",r"-E 'end\$'",r"'\(foo\)_\(bar\)'",r"'fo\?o'",r"'ação'",r"'a.ão'",r"''",r"-e foo -e bar",r"'foo' -e x",r"'/c/x'",r"'\s'",r"'\t'",r"'\d'",r"-E 'foo+'",r"-E '^(foo|FOO)'",r"-E 'a\|b'",r"'[a\|]'",r"'x*'",r"-E '(foo)?bar'",r"-E '\.'",r"-E 'fn [a-z0-9_]+\('",r"'fn.*{'",r"'.'",r"'\-'",r"-- '-x'",r"'ã'",r"'\$'",r"'\^top'",r"-E 'foo|'",r"'\(a\|b\)'",r"-E '[0-9]+'",r"'a\{0,3\}b'"]
F=["-n","-i","-v","-c","-l","-o","-on","-h","-H","-q","-A1","-B1 -n","-C1","-n -A 2","-m1","-in","-vn","-ci","-1","-s","-x","-L","-a"]
C=[f"grep {f} {p} a.txt" for p in P for f in ("-n","")]+[f"grep {f} {p} a.txt noeol.txt crlf.txt" for f in F for p in (P[0],P[1],P[4])]
C+=[f"grep -rn {x}" for x in ["foo","foo .","foo ./","foo src","foo src/","--include=*.rs foo .","--include='*.rs' foo src","--include=*.rs --include=*.ts foo .","--exclude-dir=node_modules foo .","--exclude-dir=node_modules --exclude-dir=.git foo","--exclude=*.txt foo .","-l foo src","-c foo src","-A1 foo src","-i FN src","foo src a.txt","foo nope src","'foo' --include=*.{rs,ts} .","-h foo src","foo src/*.rs","-w fn src","-E 'fn|foo' src","zzz .","foo \"$PWD/src\"","foo /c/nope","-o foo src"]]
C+=[r"grep foo src",r"grep foo nope a.txt",r"grep -s foo nope",r"grep foo empty.txt",r"grep -c foo empty.txt a.txt",r"cat a.txt | grep foo",r"cat crlf.txt | grep -n 'foo$'",r"cat crlf.txt | grep foo | od -c",r"grep foo crlf.txt | od -c",r"echo foo | grep -c foo",r"grep foo < a.txt",r"grep -n foo bin.dat",r"grep -c foo bin.dat",r"grep -l foo bin.dat",r"grep -v zzz bin.dat",r"grep -n foo a.txt | grep -v bar | cut -c1-9 | head -2",r"grep zzz a.txt || echo none",r"grep -q foo a.txt && echo yes",r"grep -rn foo src | wc -l",r"grep -n foo *.txt",r"grep foo src/*",r"grep -n $'foo' a.txt",r'grep -n "foo\\|bar" a.txt',r"grep -n foo\|bar a.txt",r"grep -n foo\\.bar a.txt",'grep -n "foo\nbar" a.txt',r"egrep 'foo|bar' a.txt",r"fgrep 'a.b' a.txt",r"grep",r"grep foo",r"grep -E 'a**' a.txt",r"grep -P 'fo+' a.txt",r"grep -n --color=never foo a.txt",r"grep -nr foo src --include '*.rs'",r"grep foo a.txt nope 2>/dev/null; echo $?",r"X=foo; grep -n $X a.txt",r"grep -n '`' a.txt",r"grep -on 'f[a-z]*' a.txt"]
S=[f"sed -n {s} {f}" for s in ["1,3p","'2p'","'2,$p'","'$p'","'1p;3p'","'3p;1p'","'1,3p;2,4p'","'5,2p'","'2,+1p'","'100,200p'","'1,2p' -s","'0,3p'","'/foo/p'","'1,/foo/p'","'2q'","\"2,3p\"","' 1 , 2 p '"] for f in ["a.txt","crlf.txt","noeol.txt","empty.txt","noeol.txt a.txt","nope","nope a.txt","src"]]+["cat a.txt | sed -n 2,3p","cat crlf.txt | sed -n 1,2p | od -c","sed -n 1,2p crlf.txt | od -c","sed 's/foo/X/' a.txt","sed -n '1,2p;1,2p' a.txt","N=2; sed -n \"${N},3p\" a.txt","N=2; sed -n $N,3p a.txt","sed -n 2,3p /c/nope/x"]
K=[f"cut {k} {f}" for k in ["-c1-3","-c2-","-c-2","-c3","-c1,3","-c0-2","-c3-1","-c 1-3","-b1-2","-d: -f1","-c1-500"] for f in ["a.txt","crlf.txt","noeol.txt","src/z.ts","a.txt noeol.txt","empty.txt","nope"]]+["cat noeol.txt | cut -c1-3","cat crlf.txt | cut -c1-9 | od -c","printf 'a\\n\\nb' | cut -c1-2 | od -c"]
# Lines that run without any process (fastline.rs).
C+=["echo $((1+2*3)) $((-7/2))","for i in 1 2 3; do echo $i; done","test -f a.txt && echo yes || echo no; basename a/b/c; dirname a/b/c","[ -d src ] && echo d; test -e nope || echo gone","test a != b && echo ne","find . -name '*.txt' | xargs wc -l","find . -name '*.txt' | xargs wc -l | sort -rn | head -5","find . -type f | sort | uniq -c | head -n 4","find src -type f | wc -l","rg -o 'fo+' -N -I . | sort | uniq -c | sort -rn | head","rg -o '^[a-z]+' . | sort","awk '/foo/{n++} END{print n}' a.txt","awk '/nothing/{n++} END{print n}' a.txt"]
C+=S+K+["cat crlf.txt | sed -n 1,2p","cat crlf.txt | cut -c1-9","cat crlf.txt | grep -v foo","grep -rn foo a.txt src/b.rs","grep -r foo src/b.rs"]

folder = d
if len(sys.argv) > 2:
    with open(sys.argv[2], encoding="utf-8") as f:
        C = [line.rstrip("\n") for line in f if line.strip()]
    folder = os.getcwd()

# The script travels in a variable: a command-line argument loses backslashes on its way to bash.
env = {**os.environ, "LANG": "C.UTF-8"}


def run(args, command):
    try:
        done = subprocess.run(args, cwd=folder, env={**env, "PARITY_CASE": command},
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
    except subprocess.TimeoutExpired:
        return "timeout", ""
    return done.returncode, done.stdout.decode("utf-8", "replace")


def compare(command):
    return (command, run([exe, *(["run", "-q"] if FASTSH else ["--raw", "-c"]), command], command),
            run([BASH, "-c", 'eval "$PARITY_CASE"'], command))


different = 0
with ThreadPoolExecutor(4) as pool:
    for command, axish, bash in pool.map(compare, C):
        # fastsh keeps the CR of CRLF files, Git grep drops it: not counted.
        if (axish[0], axish[1].replace("\r", "") if FASTSH else axish[1]) != (bash[0], bash[1].replace("\r", "") if FASTSH else bash[1]):
            different += 1
            print(f"{command!r}\n    bash  {bash[0]} {bash[1][:200]!r}\n    axish {axish[0]} {axish[1][:200]!r}")
subprocess.run([exe, "daemon", "stop"], capture_output=True)
shutil.rmtree(d, ignore_errors=True)
print(f"{len(C)} commands, {different} different")
sys.exit(1 if different else 0)
