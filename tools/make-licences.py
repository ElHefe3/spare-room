"""Collects the licence texts and the places of the source code of everything in the engine folder and in our
own programs, in engine/licences. Run it after make-engine.py:
   python tools/make-licences.py PATH/TO/ucrt64 FOLDER_WITH_THE_MSYS2_PACKAGES"""
import json,os,re,shutil,subprocess,sys
R=os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)),'..')).replace('\\','/')+'/'; U,P=(a.replace('\\','/').rstrip('/') for a in sys.argv[1:3])
O=R+'engine/licences/'; shutil.rmtree(O,ignore_errors=True); os.makedirs(O)
TAR=os.environ['SystemRoot']+'/System32/tar.exe'
tar=lambda *a:subprocess.run([TAR,*a],capture_output=True,text=True,encoding='utf8',check=True).stdout
ours={f.lower() for d in ('bin','tools','share') for f in os.listdir(R+'engine/'+d)}
rows,left,without=[],set(f for d in ('bin','tools') for f in map(str.lower,os.listdir(R+'engine/'+d))),[]
for p in sorted(f for f in os.listdir(P) if f.endswith('.pkg.tar.zst')):
    files={os.path.basename(f).lower() for f in tar('-tf',f'{P}/{p}').split('\n') if f.startswith(('ucrt64/bin/','ucrt64/share/qemu/')) and not f.endswith('/')}
    if not files&ours: continue
    left-=files; i=dict(re.findall(r'^(\w+) = (.*)$',tar('-xOf',f'{P}/{p}','.PKGINFO'),re.M)); info=tar('-xOf',f'{P}/{p}','.PKGINFO')
    base,ver=i['pkgbase'],i['pkgver'].replace(':','~'); name=i['pkgname'].replace('mingw-w64-ucrt-x86_64-',''); lic=', '.join(re.findall(r'^license = (?:spdx:)?(.*)$',info,re.M))
    own=[f for f in tar('-tf',f'{P}/{p}').split('\n') if '/share/licenses/' in f and not f.endswith('/')]
    for f in own:
        a=U+'/'+f.split('ucrt64/',1)[1]; b=O+f.split('/share/licenses/',1)[1]; os.makedirs(os.path.dirname(b),exist_ok=True); shutil.copy2(a,b)
    if not own: without.append((name,lic))
    rows.append((name,i['pkgver'],lic,i.get('url',''),f'https://repo.msys2.org/mingw/sources/{base}-{ver}.src.tar.zst'))
assert not left,f'nobody owns {left}'
shutil.copytree(U+'/share/licenses/qemu',O+'qemu',dirs_exist_ok=True)      # in a package of its own
shutil.copytree(R+'tools/licences',O,dirs_exist_ok=True)                   # not in the MSYS2 packages
without=[(n,l) for n,l in without if not os.path.isdir(O+n.replace('qemu-image-util','qemu')) and not re.search('GPL',l)]
assert not without,f'no text for {without}'
# our own programs: what is compiled into them
m=json.loads(subprocess.run(['cargo','metadata','--format-version','1','--filter-platform','x86_64-pc-windows-gnu','--locked'],cwd=R,capture_output=True,text=True,encoding='utf8',check=True).stdout)
used={n['id'] for n in m['resolve']['nodes']}; same,bare={},[]
for k in sorted((k for k in m['packages'] if k['id'] in used and k['source']),key=lambda k:k['name']):
    d=os.path.dirname(k['manifest_path']); t=[f for f in sorted(os.listdir(d)) if re.match(r'(?i)(licen[cs]e|copying|notice|copyright|unlicense)',f) and os.path.isfile(f'{d}/{f}')]
    if not t: bare.append(f"{k['name']} {k['version']}: {k['license']}, {k['repository'] or ''}")
    for f in t: same.setdefault(open(f'{d}/{f}',encoding='utf8',errors='replace').read().strip(),[]).append(f"{k['name']} {k['version']}")
with open(O+'RUST-LIBRARIES.txt','w',encoding='utf8',newline='\r\n') as f:
    f.write('Libraries compiled into spare-room-lend.exe and spare-room-use.exe, with their licence texts.\n')
    if bare: f.write('\nWithout a text of their own in the package:\n  '+'\n  '.join(bare)+'\n')
    for t,w in same.items(): f.write('\n'+'='*100+'\n'+', '.join(w)+'\n'+'-'*100+'\n'+t+'\n')
shutil.copy2(R+'LICENSE',O+'SPARE-ROOM.txt')
with open(O+'SOURCES.txt','w',encoding='utf8',newline='\r\n') as f:
    f.write("""Spare Room itself is under the MIT licence: SPARE-ROOM.txt. Its source: https://github.com/ElHefe3/spare-room

The engine folder holds separate programs and libraries by others, unchanged, as built by the MSYS2 project
(https://www.msys2.org). QEMU, the program that runs the machine, is under the GNU General Public License,
version 2: qemu/COPYING. The libraries it uses are under the licences below. Their texts are in the folders
beside this file. Where a library has no folder of its own: GPL 2 is qemu/COPYING, LGPL 2.1 is qemu/COPYING.LIB,
GPL 3 is GPL-3/COPYING and LGPL 3 is LGPL-3/COPYING.LESSER.

The complete source code of each, with the build scripts, is at the address given with it. If one of them
cannot be reached, ask the person who gave you this folder for the source code.

""")
    for n,v,l,u,s in rows: f.write(f'{n} {v}\n    licence: {l}\n    home:    {u}\n    source:  {s}\n')
print(len(rows),'packages;',len(same),'texts of Rust libraries;',len(bare),'Rust libraries without a text')
