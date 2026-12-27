"""Puts what each person needs in one folder, dist/lend for the lender and dist/use for the borrower, and each
folder in one .zip to send.
Works while an older copy is running: Windows lets a running program be renamed, not replaced."""
import filecmp,os,shutil,zipfile
R=os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)),'..')).replace('\\','/')+'/'
def put(a,b):
    os.makedirs(os.path.dirname(b),exist_ok=True)
    if os.path.exists(b):
        if filecmp.cmp(a,b): return
        old=b+'.old'; n=0
        while os.path.exists(old):
            try: os.remove(old)
            except OSError: n+=1; old=f'{b}.old{n}'
        os.rename(b,old)
        try: os.remove(old)
        except OSError: print('an older copy is still running:',b)
    shutil.copy2(a,b)
for who,parts in (('lend',('bin','share','licences')),('use',('tools','licences'))):
    O=f'{R}dist/{who}/'; put(f'{R}target/release/spare-room-{who}.exe',f'{O}spare-room-{who}.exe'); put(R+'README.md',O+'README.md'); put(f'{R}tools/start-here-{who}.txt',O+'START HERE.txt')
    os.makedirs(O+'engine/bin',exist_ok=True)
    for p in parts:
        for d,_,n in os.walk(R+'engine/'+p):
            for f in n: a=os.path.join(d,f).replace('\\','/'); put(a,O+a[len(R):])
    print(who,sum(os.path.getsize(os.path.join(d,f)) for d,_,n in os.walk(O) for f in n)>>20,'MB')
    # what is zipped is what belongs there, not what an older copy left behind
    want=[f'spare-room-{who}.exe','README.md','START HERE.txt']+[os.path.join(d,f).replace('\\','/')[len(R):] for p in parts for d,_,n in os.walk(R+'engine/'+p) for f in n]; z=f'{R}dist/spare-room-{who}.zip'
    assert os.path.exists(R+'engine/licences/qemu/COPYING'),'run make-licences.py first: QEMU may not be passed on without its licence'
    with zipfile.ZipFile(z,'w',zipfile.ZIP_DEFLATED,compresslevel=6) as f:
        for n in want: f.write(O+n,f'Spare Room ({"for the lender" if who=="lend" else "for the borrower"})/{n}')
    print(' ',z,os.path.getsize(z)>>20,'MB')
