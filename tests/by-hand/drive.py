"""Drives development builds of both programs through their console: `with Pair(...) as (use, lend)`.
Release builds do not have this console."""
import json,os,queue,subprocess,threading,time,zlib,struct
R=os.path.abspath(os.path.join(os.path.dirname(__file__),'..','..')).replace('\\','/')
def png(ppm,out):
    b=open(ppm,'rb').read(); h,d=b.split(b'\n',1); _,w,hh,_=h.split(); w,hh=int(w),int(hh)
    raw=b''.join(b'\0'+d[y*w*3:(y+1)*w*3] for y in range(hh)); c=lambda t,x:struct.pack('>I',len(x))+t+x+struct.pack('>I',zlib.crc32(t+x))
    open(out,'wb').write(b'\x89PNG\r\n\x1a\n'+c(b'IHDR',struct.pack('>IIBBBBB',w,hh,8,2,0,0,0))+c(b'IDAT',zlib.compress(raw,6))+c(b'IEND',b'')); return w,hh
def load(was=[0,0]):
    """How busy this PC was since the last call, in percent. Above 90, times mean little: the machine runs at low priority."""
    import ctypes; t=[ctypes.c_ulonglong() for _ in range(3)]; ctypes.windll.kernel32.GetSystemTimes(*map(ctypes.byref,t))
    idle,every=t[0].value,t[1].value+t[2].value; r=100-100*(idle-was[0])/max(every-was[1],1); was[:]=[idle,every]; return f'{r:.0f}%'
class Prog:
    def __init__(s,who,data,*a,port=None):
        env=dict(os.environ); 
        if port: env['SPARE_ROOM_PORT']=str(port)
        s.p=subprocess.Popen([f'{R}/target/debug/spare-room-{who}.exe','--data',data,*a],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=open(data+'.err','a'),text=True,encoding='utf8',env=env); s.q=queue.Queue()
        threading.Thread(target=lambda:[s.q.put(l.strip()) for l in s.p.stdout],daemon=True).start()
    def say(s,l,t=10):
        s.p.stdin.write((l if isinstance(l,str) else json.dumps(l))+'\n'); s.p.stdin.flush(); return s.q.get(timeout=t)
    def state(s): return json.loads(s.say('state'))
    def shot(s,name):
        s.say(f'shot {name}.ppm'); n=png(name+'.ppm',name+'.png'); os.remove(name+'.ppm'); return n
    def end(s): s.p.kill(); s.p.wait()
