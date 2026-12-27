"""Restarts the system from inside, writes, and starts again: restart.py DATA [relay]"""
import subprocess,sys,time
from drive import *
data=sys.argv[1]
if 'relay' in sys.argv: os.environ['SPARE_ROOM_RELAY']='1'
u=Prog('use',data+'/use','--quiet',port=47801); l=Prog('lend',data+'/lend','--quiet')
for p in (u,l): p.p.stdin.write('open\n'); p.p.stdin.flush()
def wait(f,t):
    e=time.time()+t
    while time.time()<e:
        try:
            if f(): return True
        except (KeyError,TypeError): pass
        time.sleep(.3)
    return False
room=lambda:u.state()['rooms'][0]
t=time.time(); assert wait(lambda:room()['status'] and room()['path'],40),l.state()['link']; i=room()['id']; print(f'connected after {time.time()-t:.0f}s, path: {room()["path"]}',flush=True)
S=['ssh','-p',str(room()['room']['ssh_port']),'-i',data+'/use/ssh_key','-o','IdentitiesOnly=yes','-o','StrictHostKeyChecking=no','-o','UserKnownHostsFile=/dev/null','-o','ConnectTimeout=5','arch@127.0.0.1']
g=lambda c:subprocess.run(S+[c],capture_output=True,text=True).stdout.strip()
def up(): t=time.time(); return f'{time.time()-t:.0f}s' if wait(lambda:g('echo hi')=='hi',100) else 'NOT UP'
try:
    a=l.state()['totals']['down_gb']; t=time.time(); u.say({'do':'start','id':i}); up(); print(f'signed in after {time.time()-t:.0f}s, fetched {1000*(l.state()["totals"]["down_gb"]-a):.0f} MB; path {room()["path"]}',flush=True)
    b=g('cat /proc/sys/kernel/random/boot_id'); g('head -c 20M /dev/urandom > r1; sha256sum r1 > r1.sum; sync; sudo systemctl reboot'); time.sleep(5); t=time.time()
    assert wait(lambda:g('cat /proc/sys/kernel/random/boot_id') not in('',b),100); print(f'restarted from inside: back after {time.time()-t:.0f}s;',g('sha256sum -c r1.sum'),flush=True)
    g('head -c 20M /dev/urandom > r2; sha256sum r2 > r2.sum; sync'); u.say({'do':'stop','id':i,'now':True}); assert wait(lambda:l.state()['shared']['state']=='off',40)
    print('switched off at the wall; copy kept:',os.path.exists(data+'/lend/copy/index'))
    assert wait(lambda:room()['status']['can_start'],10); t=time.time(); u.say({'do':'start','id':i}); up(); print(f'started again after {time.time()-t:.0f}s: written after the restart:',g('sha256sum -c r2.sum'),'|',g('rm r1* r2*; sync; sudo dmesg | grep -icE "btrfs.*(error|corrupt)|i/o error"'),'disk errors',flush=True)
    u.say({'do':'stop','id':i,'now':False}); wait(lambda:l.state()['shared']['state']=='off',40)
finally: u.end(); l.end()
