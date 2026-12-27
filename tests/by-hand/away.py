"""Pause, close the borrower's program, open it again, continue: away.py DATA. The machine must be the same run."""
import subprocess,sys,time
from drive import *
data=sys.argv[1]; os.environ['SPARE_ROOM_RESTART']='3000'
def use(): p=Prog('use',data+'/use','--quiet',port=47801); p.p.stdin.write('open\n'); p.p.stdin.flush(); return p
u=use(); l=Prog('lend',data+'/lend','--quiet'); l.p.stdin.write('open\n'); l.p.stdin.flush(); T0=time.time()
def wait(f,t):
    e=time.time()+t
    while time.time()<e:
        try:
            if f(): return True
        except (KeyError,TypeError,IndexError): pass
        time.sleep(.2)
    return False
say=lambda *a:print(f'[{time.time()-T0:4.0f}s, PC {load()}]',*a,flush=True); room=lambda:u.state()['rooms'][0]
try:
    assert wait(lambda:room()['status']['can_start'],40),(l.state()['link'],room()); i=room()['id']
    r=l.state()['rules']; r.update(open=True,cores=3,cpu_percent=70,gpu=False,ram_mb=512,storage_gb=10,net_mbps=0,keep_copy=True,hold_minutes=60); l.say({'do':'rules','rules':r})
    S=['ssh','-p',str(room()['room']['ssh_port']),'-i',data+'/use/ssh_key','-o','IdentitiesOnly=yes','-o','StrictHostKeyChecking=no','-o','UserKnownHostsFile=/dev/null','-o','ConnectTimeout=5','arch@127.0.0.1']
    def g(c):
        try: return subprocess.run(S+[c],capture_output=True,text=True,timeout=20).stdout.strip()
        except subprocess.TimeoutExpired: return ''
    t=time.time(); say(u.say({'do':'start','id':i}),u.say({'do':'start','id':i}),'(the second one must be refused)'); assert wait(lambda:g('echo hi')=='hi',150),'not in'; say(f'signed in after {time.time()-t:.0f}s')
    b=g('cat /proc/sys/kernel/random/boot_id; sudo sh -c "echo kept > /run/kept"'); u.say({'do':'hold','id':i,'on':True}); assert wait(lambda:l.state()['shared']['state']=='paused',10); u.end(); say('paused, borrower closed'); time.sleep(20); say('lender:',l.state()['shared']['state'],l.state()['shared']['why'])
    u=use(); assert wait(lambda:room()['status']['held'],40); u.say({'do':'hold','id':i,'on':False}); t=time.time(); ok=wait(lambda:g('cat /run/kept')=='kept',40); say('continued:',ok,f'{time.time()-t:.1f}s, same run:',g('cat /proc/sys/kernel/random/boot_id')==b)
    def reboot(what,wish):
        g("sudo sh -c 'setsid sh -c \"sleep 3; systemctl reboot\" >/dev/null 2>&1 </dev/null &'"); seen=[]; e=time.time()+45; n=0; old=l.state()['totals']
        while time.time()<e:
            q=l.state()['shared']; k=(q['state'],q['held'])
            if not seen or seen[-1]!=k: seen.append(k)
            if any(x[0]=='stopping' for x in seen): u.say(wish); n+=1
            if n>3 and q['state']!='stopping': break
        say(what,seen,f'wish sent {n} times'); return n>0
    assert reboot('a pause during a restart from inside:',{'do':'hold','id':i,'on':True}),'the restart was not seen'
    ok=wait(lambda:l.state()['shared']['state']=='paused',30); say('paused afterwards (must be True):',ok); assert ok
    say('continue:',u.say({'do':'hold','id':i,'on':False})); ok=wait(lambda:g('cat /proc/sys/kernel/random/boot_id') not in ('',b),200); q=l.state()['shared']; say('in again, a new run (must be True):',ok,q['state'],q['held'],f"{q['now']['cpu']:.0f}% processor"); assert ok
    assert reboot('a stop during a restart from inside:',{'do':'stop','id':i,'now':True}),'the restart was not seen'
    time.sleep(8); q=l.state()['shared']['state']; say('stopped (must be off):',q); assert q=='off'
finally: u.end(); l.end()
