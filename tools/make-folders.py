"""Puts what each person needs in one folder: dist/lend for the lender, dist/use for the borrower.
Works while an older copy is running: Windows lets a running program be renamed, not replaced."""
import filecmp,os,shutil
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
for who,parts in (('lend',('bin','share')),('use',('tools',))):
    O=f'{R}dist/{who}/'; put(f'{R}target/release/spare-room-{who}.exe',f'{O}spare-room-{who}.exe'); put(R+'README.md',O+'README.md')
    os.makedirs(O+'engine/bin',exist_ok=True)
    for p in parts:
        for d,_,n in os.walk(R+'engine/'+p):
            for f in n: a=os.path.join(d,f).replace('\\','/'); put(a,O+a[len(R):])
    print(who,sum(os.path.getsize(os.path.join(d,f)) for d,_,n in os.walk(O) for f in n)>>20,'MB')
