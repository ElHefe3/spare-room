"""Follows the logs of the programs in use on this PC and prints what matters: watch.py [STATE_FILE]
Every event and error is printed, the ten-second lines only when something in them is unusual."""
import json,os,re,sys,time
sys.stdout.reconfigure(encoding='utf8')
base=os.environ['LOCALAPPDATA']+'/SpareRoom/'; keep=sys.argv[1] if len(sys.argv)>1 else None
try: at=json.load(open(keep))
except Exception: at={}
said={}
def once(key,s,every=120):
    if time.time()-said.get(key,0)>every: said[key]=time.time(); print(s[:420],flush=True)
def look(who,l):
    if re.search(r'processor \d+%.*Mbps',l):
        ms=[int(x) for x in re.findall(r'(\d+) ms',l)]; busy=re.search(r'PC (\d+)% busy, (\d+) MB free',l); unsent=re.search(r'unsent (\d+) MB',l)
        if ms and ms[-1]>700: once(who+'ms','SLOW ROUND TRIP '+l)
        if busy and (int(busy[1])>=95 or int(busy[2])<400): once(who+'busy','LENDER PC SHORT OF ROOM '+l)
        if unsent and int(unsent[1])>200: once(who+'unsent','MANY CHANGES WAITING '+l)
        if 'relay' in l: once(who+'relay','ON A RELAY '+l,600)
    elif ' screen: ' in l and 'pictures a second' in l:
        m=re.search(r'next picture (\d+) ms',l)
        if m and int(m[1])>600: once(who+'lag','SLOW SCREEN '+l)
    else: once(l[24:] if l.startswith('20') else l,f'{who}: {l}',30)
def lines(who):
    p=base+who+'/log.txt'
    try: size=os.path.getsize(p)
    except OSError: return
    n=at.get(who,0)
    if size<n: # a new file: first the end of the old one
        try: f=open(base+who+'/log.old.txt','rb'); f.seek(n); yield from f.read().decode('utf8','replace').splitlines()
        except OSError: pass
        n=0
    if size>n:
        f=open(p,'rb'); f.seek(n); b=f.read(); b=b[:b.rfind(b'\n')+1]; at[who]=n+len(b); yield from b.decode('utf8','replace').splitlines()
while True:
    for who in ('use','lend'):
        for l in lines(who):
            if l.strip(): look(who,l)
    if keep: json.dump(at,open(keep,'w'))
    time.sleep(1)
