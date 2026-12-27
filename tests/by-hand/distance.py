"""The real case: everything between the two PCs is far apart. distance.py DATA RELAY_EXE [ONE_WAY_MS=87.5] [MBPS=20]
DATA holds a paired `use` and `lend` with an Arch disk (it is made if missing). Prints how long things take."""
import subprocess,sys,time
from drive import *
import far
data,exe=sys.argv[1],sys.argv[2]; ms=float(sys.argv[3]) if len(sys.argv)>3 else 87.5; mbps=float(sys.argv[4]) if len(sys.argv)>4 else 20
fresh=not os.path.exists(data+'/use/settings.json'); os.makedirs(data,exist_ok=True)
relay,url=far.start(exe,ms,mbps); os.environ['SPARE_ROOM_RELAY']='1'
u=Prog('use',data+'/use','--quiet',port=47801); l=Prog('lend',data+'/lend','--quiet'); T0=time.time()
for p in (u,l): p.p.stdin.write('open\n'); p.p.stdin.flush()
def wait(f,t):
    e=time.time()+t
    while time.time()<e:
        try:
            if f(): return True
        except (KeyError,TypeError,IndexError): pass
        time.sleep(.1)
    return False
say=lambda *a:print(f'[{time.time()-T0:5.0f}s, PC {load()}]',*a,flush=True); room=lambda:u.state()['rooms'][0]; st=lambda:room()['status']
try:
    time.sleep(2); u.say({'do':'relay','url':url}); u.say({'do':'settings','name':'Me','internet':True}); l.say({'do':'settings','name':'A spare room','internet':True})
    assert wait(lambda:'Ready' in u.state()['net'],40),u.state()['net']; say(u.state()['net'])
    if fresh: say('pair',l.say({'do':'pair','code':u.say({'do':'invite'}).split(' ',1)[1]}))
    assert wait(lambda:room()['path'] and st(),40),l.state()['link']; i=room()['id']; say(room()['path'],'| lender sees:',l.state()['link'])
    if not room()['room']['disk']: u.say({'do':'arch','id':i,'gb':20}); assert wait(lambda:room()['room']['disk'],240),room()['busy']; say('Arch disk made')
    r=l.state()['rules']; r.update(open=True,cores=3,cpu_percent=70,gpu=False,ram_mb=512,storage_gb=10,net_mbps=0,keep_copy=True,hold_minutes=60); l.say({'do':'rules','rules':r})
    S=['ssh','-p',str(room()['room']['ssh_port']),'-i',data+'/use/ssh_key','-o','IdentitiesOnly=yes','-o','StrictHostKeyChecking=no','-o','UserKnownHostsFile=/dev/null','-o','ConnectTimeout=15','arch@127.0.0.1']
    g=lambda c:subprocess.run(S+[c],capture_output=True,text=True).stdout.strip()
    for k in range(int(os.environ.get('STARTS','2'))):
        assert wait(lambda:st()['can_start'],30),st(); a=l.state()['totals']['down_gb']; t=time.time(); u.say({'do':'start','id':i})
        if not wait(lambda:st()['state']=='running',15): say('refused:',st()['why']); break
        ok=wait(lambda:g('echo hi')=='hi',280 if k else 480); say(f'start {k+1}: {"signed in after" if ok else "NOT in"} {time.time()-t:.0f}s, fetched {1000*(l.state()["totals"]["down_gb"]-a):.0f} MB;',g('systemd-analyze | head -1'))
        say('  settings step:',g('systemd-analyze blame | grep cloud-init-network'),'| asks for network-config:',g('sudo grep -c "network-config" /var/log/cloud-init.log'))
        if k==0:
            say('  20 small saves, each made safe:',g('python3 -c "import os,time\nt=time.time()\nfor i in range(20):\n f=open(\'a%d\'%i,\'w\');f.write(\'x\'*100);f.flush();os.fsync(f.fileno())\nprint(round(time.time()-t,1),\'s\')"'))
            say('  20 empty syncs of the disk:',g('python3 -c "import os,time\nd=os.open(\'/dev/vda\',os.O_RDONLY) if os.access(\'/dev/vda\',4) else os.open(\'a0\',os.O_RDWR)\nt=time.time()\nfor i in range(20): os.fsync(d)\nprint(round(time.time()-t,1),\'s\')"'))
            up=subprocess.Popen(S+['head -c 45M /dev/urandom'],stdout=subprocess.PIPE); t=time.time(); time.sleep(3)
            say('  10 small saves during a long upload:',g('python3 -c "import os,time\nt=time.time()\nfor i in range(10):\n f=open(\'b%d\'%i,\'w\');f.write(\'x\'*100);f.flush();os.fsync(f.fileno())\nprint(round(time.time()-t,1),\'s\')"')); n=len(up.stdout.read()); say(f'  the upload: {n*8/1e6/(time.time()-t):.0f} Mbps')
            b=g('cat /proc/sys/kernel/random/boot_id'); t=time.time(); u.say({'do':'hold','id':i,'on':True}); wait(lambda:l.state()['shared']['state']=='paused',10); say(f'  paused after {time.time()-t:.1f}s; borrower sees held:',wait(lambda:st()['held'],5))
            time.sleep(4); c1=l.state()['shared']['now']['cpu']; t=time.time(); u.say({'do':'hold','id':i,'on':False}); wait(lambda:g('echo hi')=='hi',30); say(f'  processor while paused {c1:.1f}%; signed in again {time.time()-t:.1f}s after Continue; same run:',g('cat /proc/sys/kernel/random/boot_id')==b)
            u.say('screen '+i); time.sleep(3); g("sudo sh -c 'setsid sh -c \"for i in \\$(seq 600); do echo \\$i > /dev/tty1; sleep 0.02; done\" >/dev/null 2>&1 </dev/null &'"); time.sleep(1); n0=int(u.say('pictures')); time.sleep(4); say(f'  pictures a second on the screen: {(int(u.say("pictures"))-n0)/4:.0f}')
        u.say({'do':'stop','id':i,'now':False}); t=time.time(); wait(lambda:l.state()['shared']['state']=='off',90); say(f'  off after {time.time()-t:.0f}s',l.state()['shared']['why'])
finally: u.end(); l.end(); relay.kill()
