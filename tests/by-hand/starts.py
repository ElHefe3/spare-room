"""How long a start takes on a slow line: starts.py DATA MS,MBPS keep|nokeep STARTS [relay]
DATA holds a paired `use` and `lend` with an Arch disk. Prints seconds until SSH answers and MB fetched."""
import subprocess,sys,time
from drive import *
data,line,keep,n=sys.argv[1],sys.argv[2],sys.argv[3]=='keep',int(sys.argv[4])
os.environ['SPARE_ROOM_LINE']=line
if 'relay' in sys.argv: os.environ['SPARE_ROOM_RELAY']='1'
u=Prog('use',data+'/use','--quiet',port=47801); l=Prog('lend',data+'/lend','--quiet')
for p in (u,l): p.p.stdin.write('open\n'); p.p.stdin.flush()
def wait(f,t):
    e=time.time()+t
    while time.time()<e:
        if f(): return True
        time.sleep(.3)
    return False
try:
    assert wait(lambda:l.state()['link'].startswith('Connected'),30),l.state()['link']
    r=l.state()['rules']; r.update(open=True,cores=3,cpu_percent=70,gpu=False,ram_mb=512,storage_gb=10,net_mbps=0,keep_copy=keep); l.say({'do':'rules','rules':r})
    room=u.state()['rooms'][0]; i=room['id']; wait(lambda:u.state()['rooms'][0]['path'],5); print('path:',u.state()['rooms'][0]['path'],flush=True)
    S=['ssh','-p',str(room['room']['ssh_port']),'-i',data+'/use/ssh_key','-o','IdentitiesOnly=yes','-o','StrictHostKeyChecking=no','-o','UserKnownHostsFile=/dev/null','-o','ConnectTimeout=3','arch@127.0.0.1']
    for k in range(n):
        assert wait(lambda:u.state()['rooms'][0]['status']['can_start'],10),u.state()['rooms'][0]['status']
        a=l.state()['totals']['down_gb']; t=time.time(); u.say({'do':'start','id':i}); wait(lambda:u.state()['rooms'][0]['status']['state']!='off' or u.state()['rooms'][0]['status']['why'],10); s=u.state()['rooms'][0]['status']
        if s['state']=='off': print('refused:',s['why']); break
        ok=wait(lambda:subprocess.run(S+['true'],capture_output=True).returncode==0,150); e=time.time()-t
        o=subprocess.run(S+['systemd-analyze | head -1; cat count 2>/dev/null | wc -l; echo x>>count; sync; sudo dmesg | grep -icE "btrfs.*error|i/o error"'],capture_output=True,text=True).stdout.split('\n')
        print(f'start {k+1}: {"signed in after" if ok else "NOT in"} {e:.0f}s, fetched {1000*(l.state()["totals"]["down_gb"]-a):.0f} MB; {o[0][:90]}; starts counted on its disk {o[1]}, disk errors {o[2]}',flush=True)
        if 'learn' in sys.argv: time.sleep(max(0,93-(time.time()-t)))
        u.say({'do':'stop','id':i,'now':False}); t=time.time(); wait(lambda:l.state()['shared']['state']=='off',50); print(f'   off after {time.time()-t:.0f}s {l.state()["shared"]["why"]}',flush=True)
finally: u.end(); l.end()
