
"""Times axish and fastsh side by side through their MCP servers."""
import json,subprocess,time,os,sys,statistics,tempfile
# python bench/fastsh_compare.py <axish.exe> <fastsh.exe> <django checkout> [case ...]
# N sets the calls per case and GAP the seconds between them.
AX,FS,BIG=sys.argv[1:4]
class M:
    def __init__(s,cmd,env=None):
        s.p=subprocess.Popen(cmd,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,env=env)
        s.n=0
        s.call('initialize',{'protocolVersion':'2025-06-18','capabilities':{},'clientInfo':{'name':'bench','version':'1'}})
        s.send({'jsonrpc':'2.0','method':'notifications/initialized'})
    def send(s,m): s.p.stdin.write((json.dumps(m)+'\n').encode()); s.p.stdin.flush()
    def recv(s): 
        while True:
            m=json.loads(s.p.stdout.readline())
            if 'id' in m: return m
    def call(s,method,params):
        s.n+=1; s.send({'jsonrpc':'2.0','id':s.n,'method':method,'params':params}); return s.recv()
fenv=dict(os.environ,LOCALAPPDATA=tempfile.mkdtemp(prefix='fastsh-bench-'))
ax=M([AX,'--mcp']); fs=M([FS,'mcp'],fenv)
def axcall(c,cwd): return ax.call('tools/call',{'name':'exec','arguments':{'command':c,'cwd':cwd}})
def fscall(c,cwd): return fs.call('tools/call',{'name':'run','arguments':{'cmd':c,'cwd':cwd}})
CASES={
 'echo':'echo ok',
 'pwd':'pwd',
 'arith':'echo $((1+2*3))',
 'loop':'for i in 1 2 3 4 5; do echo $i; done',
 'ls':'ls -la django',
 'cat':'cat django/db/models/query.py',
 'head':'head -n 50 django/db/models/query.py',
 'sed-n':"sed -n '100,200p' django/db/models/query.py",
 'wc':'wc -l django/db/models/query.py',
 'grep-file':"grep -n 'def ' django/db/models/query.py",
 'grep-r':"grep -rn 'class QuerySet' django",
 'grep-r-new':"grep -rn 'absent_{n}' django",
 'rg':"rg -n 'def get_queryset' .",
 # `{n}` is new on every call: a pattern that no server has seen.
 'rg-new':"rg -n 'absent_{n}' .",
 'rg-l':"rg -l 'import os' django",
 'rg-count':"rg -c 'def ' django",
 'rg-files':'rg --files django',
 'find':"find django -name '*.py'",
 'fd':'fd -e py . django',
 'pipe-sort':"rg -o '^from [a-z]+' django -N -I | sort | uniq -c | sort -rn | head",
 'pipe-wc':"find django -name '*.py' | xargs wc -l | sort -rn | head -5",
 'awk':"awk '/def /{n++} END{print n}' django/db/models/query.py",
 'jq':"jq -r .name package.json",
 'stat-chain':'test -f setup.py && echo yes || echo no; basename a/b/c; dirname a/b/c',
 'heredoc-py':"python - <<'E'\nprint(1+1)\nE",
 'python-c':'python -c "import json,re,pathlib;print(1)"',
 'node':'node -e "console.log(1)"',
 'git-status':'git status --short',
 'git-log':'git log --oneline -20',
 'cargo-v':'cargo --version',
 'pwsh':'Get-ChildItem django | Select-Object -First 3 Name',
 'cmd-builtin':'where git',
 'subshell':'(cd django && ls | head -3)',
 'var-sub':'x=$(git rev-parse --short HEAD); echo $x',
}
def text(r):
    try: return r['result']['content'][0]['text']
    except Exception: return json.dumps(r)
only=sys.argv[4:]
N=int(os.environ.get('N','50'))
rows=[]
for name,c in CASES.items():
    if only and name not in only: continue
    res={}
    for k,f in (('axish',axcall),('fastsh',fscall)):
        t=time.perf_counter(); r=f(c.replace('{n}','0'),BIG); first=(time.perf_counter()-t)*1000
        ts=[]
        for i in range(N):
            time.sleep(float(os.environ.get('GAP','0.03')))
            line=c.replace('{n}',str(i+1))
            t=time.perf_counter(); r=f(line,BIG); ts.append((time.perf_counter()-t)*1000)
        res[k]=(first,statistics.median(ts),text(r))
    a,b=res['axish'],res['fastsh']
    rows.append((name,a,b))
    print('%-12s axish %8.2f (1st %8.2f) %6dB | fastsh %8.2f (1st %8.2f) %6dB  %s'%(name,a[1],a[0],len(a[2]),b[1],b[0],len(b[2]),'LOSE' if a[1]>b[1] else ''),flush=True)
    if only and os.environ.get('SHOW'): print('--AX',a[2][:600]); print('--FS',b[2][:600])
