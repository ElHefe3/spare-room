"""The borrower's own relay goes away and comes back: relay_lost.py DATA RELAY_EXE
DATA holds a paired `use` and `lend` (distance.py makes them). No machine is started. The middle part goes
through iroh's public relays."""
import sys,time
from drive import *
import far
data,exe=sys.argv[1:3]; os.environ['SPARE_ROOM_RELAY']='1'
relay,url=far.start(exe,20,0)
u=Prog('use',data+'/use','--quiet',port=47801); l=Prog('lend',data+'/lend','--quiet'); T0=time.time()
for p in (u,l): p.p.stdin.write('open\n'); p.p.stdin.flush()
last=''
def until(f,t,what):
    global last
    e=time.time()+t
    while time.time()<e:
        n=u.state()['net']; r=u.state()['rooms'][0]['path']; k=l.state()['link']; now=f'{n} | room: {r.split(",")[0]} | lender: {k.split(",")[0]}'
        if now!=last: last=now; print(f'[{time.time()-T0:4.0f}s]',now,flush=True)
        if f(n,k): print(f'[{time.time()-T0:4.0f}s] ok:',what,flush=True); return
        time.sleep(.3)
    print('NOT in time:',what,flush=True)
try:
    time.sleep(2); u.say({'do':'relay','url':url})
    until(lambda n,k:'own relay' in n and 'Ready' in n and '127.0.0.1' in k,30,'connected through the own relay')
    relay.kill(); until(lambda n,k:'public' in n and k.startswith('Connected') and '127.0.0.1' not in k,60,'fell back to a public relay')
    relay=far.relay_only(exe); until(lambda n,k:'Ready' in n and '127.0.0.1' in k,110,'back on the own relay')
finally: u.end(); l.end(); relay.kill()
