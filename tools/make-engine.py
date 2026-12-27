"""Builds the engine folder from an unpacked MSYS2 QEMU: the program and only the libraries it loads.
   python tools/make-engine.py PATH/TO/ucrt64"""
import os,shutil,struct,sys
R=sys.argv[1].rstrip('/')+'/'; B=R+'bin/'; O=os.path.join(os.path.dirname(os.path.abspath(__file__)),'..','engine')+'/'
have={f.lower():f for f in os.listdir(B)}
def imports(p):
    d=open(p,'rb').read(); pe=struct.unpack_from('<I',d,60)[0]; n,oh=struct.unpack_from('<H',d,pe+6)[0],struct.unpack_from('<H',d,pe+20)[0]; o=pe+24
    secs=[struct.unpack_from('<IIII',d,o+oh+40*i+8) for i in range(n)]
    off=lambda r: next(r-va+ra for vs,va,rs,ra in secs if va<=r<va+max(vs,rs))
    for idx,step,nm in ((1,20,12),(13,32,4)):
        r=struct.unpack_from('<I',d,o+112+8*idx)[0]
        q=off(r) if r else None
        while q and struct.unpack_from('<I',d,q+nm)[0]:
            s=off(struct.unpack_from('<I',d,q+nm)[0]); yield d[s:d.index(b'\0',s)].decode().lower(); q+=step
def collect(start,to):
    os.makedirs(O+to,exist_ok=True); todo,seen=list(start),set()
    while todo:
        f=todo.pop()
        if f in seen or f not in have: continue
        seen.add(f); todo+=imports(B+have[f]); shutil.copy2(B+have[f],O+to+'/'+have[f])
    print(to,len(seen),'files',sum(os.path.getsize(O+to+'/'+f) for f in os.listdir(O+to))>>20,'MB')
collect(['qemu-system-x86_64.exe','sdl3.dll','libegl.dll','libglesv2.dll'],'bin')   # the last three are loaded late, so no list names them
collect(['qemu-img.exe'],'tools')                       # borrower only
os.makedirs(O+'share',exist_ok=True)
for f in ('bios-256k.bin','kvmvapic.bin','vgabios-stdvga.bin','vgabios-virtio.bin','linuxboot_dma.bin'): shutil.copy2(R+'share/qemu/'+f,O+'share/'+f)
shutil.copytree(R+'share/qemu/keymaps',O+'share/keymaps',dirs_exist_ok=True)
