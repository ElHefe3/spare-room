"""Puts the two PCs far apart, for everything between them: far.py RELAY_EXE [ONE_WAY_MS] [MBPS]
Runs iroh-relay on this PC, reachable only through a delay. Set the borrower's own relay to the address it
prints, and start both development builds with SPARE_ROOM_RELAY=1, so that they cannot find a direct path.
(cargo install iroh-relay --features server)"""
import os,socket,subprocess,sys,tempfile,threading,time,queue,ctypes
ctypes.WinDLL('winmm').timeBeginPeriod(1)
def relay_only(exe):
    d=tempfile.mkdtemp(); c=d+'/relay.toml'; open(c,'w').write('enable_relay = true\nhttp_bind_addr = "127.0.0.1:3340"\nenable_metrics = false\nenable_quic_addr_discovery = false\n')
    return subprocess.Popen([exe,'--config-path',c],stdout=open(d+'/log','w'),stderr=subprocess.STDOUT)
def start(exe,ms=87.5,mbps=0,port=3341):
    # each of the two connections to the relay gets half of the way
    relay=relay_only(exe)
    l=socket.create_server(('127.0.0.1',port)); half=ms/2000
    def pipe(a,b):
        q=queue.Queue(); free=[0.0]
        def read():
            while True:
                try: x=a.recv(65536)
                except OSError: x=b''
                now=time.perf_counter(); free[0]=max(free[0],now)+(len(x)*8/mbps/1e6 if mbps else 0); q.put((free[0]+half,x))
                if not x: return
        threading.Thread(target=read,daemon=True).start()
        while True:
            t,x=q.get(); w=t-time.perf_counter()
            if w>0: time.sleep(w)
            try:
                if not x: b.shutdown(socket.SHUT_WR); return
                b.sendall(x)
            except OSError: return
    def serve():
        while True:
            a,_=l.accept()
            try: b=socket.create_connection(('127.0.0.1',3340))
            except OSError: a.close(); continue
            for s in (a,b): s.setsockopt(socket.IPPROTO_TCP,socket.TCP_NODELAY,1)
            for p in ((a,b),(b,a)): threading.Thread(target=pipe,args=p,daemon=True).start()
    threading.Thread(target=serve,daemon=True).start()
    return relay,f'http://127.0.0.1:{port}'
if __name__=='__main__':
    r,u=start(sys.argv[1],*(float(x) for x in sys.argv[2:])); print(u,flush=True)
    try: r.wait()
    finally: r.kill()
