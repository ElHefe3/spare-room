# from Windows: what the running engine process is allowed to do
import ctypes as C,sys
k=C.WinDLL('kernel32',use_last_error=True);a=C.WinDLL('advapi32',use_last_error=True);n=C.WinDLL('ntdll');pid=int(sys.argv[1])
k.OpenProcess.restype=C.c_void_p;p=C.c_void_p(k.OpenProcess(0x1000,False,pid));t=C.c_void_p()
a.OpenProcessToken(p,8,C.byref(t))
def q(c,s=4096):
    b=C.create_string_buffer(s);r=C.c_ulong();a.GetTokenInformation(t,c,b,s,C.byref(r));return b
u=lambda b,o=0:int.from_bytes(b.raw[o:o+4],'little')
def sid(v): s=C.c_wchar_p();a.ConvertSidToStringSidW(C.c_void_p(v),C.byref(s));return s.value
print('in an AppContainer:',bool(u(q(29))))
b=q(30);print('capabilities:',[sid(int.from_bytes(b.raw[8+16*i:16+16*i],'little')) for i in range(u(b))])
b=q(25);v=sid(int.from_bytes(b.raw[:8],'little'));print('integrity:',{'S-1-16-4096':'Low','S-1-16-8192':'Medium'}.get(v,v))
j=C.c_int();k.IsProcessInJob(p,None,C.byref(j));print('in a job:',bool(j.value))
