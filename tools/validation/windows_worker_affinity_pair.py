"""Windows-only actual unchanged debug worker matrix; diagnostic affinity, not a gate."""
import ctypes as C, ctypes.wintypes as W
import json, os, pathlib, re, statistics, subprocess, sys, time, msvcrt
K=C.WinDLL("kernel32", use_last_error=True)
class STARTUPINFO(C.Structure):
    _fields_=[("cb",W.DWORD),("lpReserved",W.LPWSTR),("lpDesktop",W.LPWSTR),("lpTitle",W.LPWSTR),("dwX",W.DWORD),("dwY",W.DWORD),("dwXSize",W.DWORD),("dwYSize",W.DWORD),("dwXCountChars",W.DWORD),("dwYCountChars",W.DWORD),("dwFillAttribute",W.DWORD),("dwFlags",W.DWORD),("wShowWindow",W.WORD),("cbReserved2",W.WORD),("lpReserved2",C.POINTER(W.BYTE)),("hStdInput",W.HANDLE),("hStdOutput",W.HANDLE),("hStdError",W.HANDLE)]
class PROCESS_INFORMATION(C.Structure):
    _fields_=[("hProcess",W.HANDLE),("hThread",W.HANDLE),("dwProcessId",W.DWORD),("dwThreadId",W.DWORD)]
K.CreateProcessW.argtypes=[W.LPCWSTR,W.LPWSTR,C.c_void_p,C.c_void_p,W.BOOL,W.DWORD,C.c_void_p,W.LPCWSTR,C.POINTER(STARTUPINFO),C.POINTER(PROCESS_INFORMATION)];K.CreateProcessW.restype=W.BOOL
K.GetProcessAffinityMask.argtypes=[W.HANDLE,C.POINTER(C.c_size_t),C.POINTER(C.c_size_t)];K.GetProcessAffinityMask.restype=W.BOOL
K.SetProcessAffinityMask.argtypes=[W.HANDLE,C.c_size_t];K.SetProcessAffinityMask.restype=W.BOOL
K.ResumeThread.argtypes=[W.HANDLE];K.ResumeThread.restype=W.DWORD
K.WaitForSingleObject.argtypes=[W.HANDLE,W.DWORD];K.WaitForSingleObject.restype=W.DWORD
K.GetProcessTimes.argtypes=[W.HANDLE,*([C.POINTER(W.FILETIME)]*4)];K.GetProcessTimes.restype=W.BOOL
K.GetExitCodeProcess.argtypes=[W.HANDLE,C.POINTER(W.DWORD)];K.GetExitCodeProcess.restype=W.BOOL
K.TerminateProcess.argtypes=[W.HANDLE,W.UINT];K.TerminateProcess.restype=W.BOOL
K.CloseHandle.argtypes=[W.HANDLE];K.CloseHandle.restype=W.BOOL
def checked(value):
    if not value:raise C.WinError(C.get_last_error())
def filetime(x):return ((x.dwHighDateTime<<32)|x.dwLowDateTime)/10000
def run(binary, log, same_core):
    # Create suspended so the diagnostic affinity is selected before a
    # single test instruction runs. Production/test-source affinity unchanged.
    with log.open("wb") as out,open(os.devnull,"rb") as source:
        hout=msvcrt.get_osfhandle(out.fileno());hin=msvcrt.get_osfhandle(source.fileno())
        os.set_handle_inheritable(hout,True);os.set_handle_inheritable(hin,True)
        startup=STARTUPINFO();startup.cb=C.sizeof(startup);startup.dwFlags=0x100
        startup.hStdInput=hin;startup.hStdOutput=hout;startup.hStdError=hout
        info=PROCESS_INFORMATION()
        args=[str(binary),"compositor::fractional_tests::actual_fractional_worker_matrix_matches_full_raw_reference","--exact","--nocapture","--test-threads=1"]
        command=C.create_unicode_buffer(subprocess.list2cmdline(args))
        checked(K.CreateProcessW(str(binary),command,None,None,True,0x4|0x08000000,None,None,C.byref(startup),C.byref(info)))
        try:
            affinity=C.c_size_t();system=C.c_size_t()
            checked(K.GetProcessAffinityMask(info.hProcess,C.byref(affinity),C.byref(system)))
            initial=affinity.value
            selected=initial & -initial if same_core else initial
            if same_core:checked(K.SetProcessAffinityMask(info.hProcess,selected))
            actual=C.c_size_t();checked(K.GetProcessAffinityMask(info.hProcess,C.byref(actual),C.byref(system)))
            assert actual.value==selected
            began=time.monotonic()
            assert K.ResumeThread(info.hThread)!=0xffffffff
            wait=K.WaitForSingleObject(info.hProcess,300000)
            if wait!=0:
                K.TerminateProcess(info.hProcess,99);K.WaitForSingleObject(info.hProcess,5000)
                raise RuntimeError(f"matrix timeout/wait status {wait}")
            wall_ms=(time.monotonic()-began)*1000
            creation,exit,kernel,user=[W.FILETIME() for _ in range(4)]
            checked(K.GetProcessTimes(info.hProcess,*[C.byref(x) for x in [creation,exit,kernel,user]]))
            code=W.DWORD();checked(K.GetExitCodeProcess(info.hProcess,C.byref(code)))
            return dict(exit_code=code.value,wall_ms=wall_ms,cpu_ms=filetime(kernel)+filetime(user),available_affinity=hex(initial),actual_affinity=hex(actual.value))
        finally:
            K.CloseHandle(info.hThread);K.CloseHandle(info.hProcess)
            os.set_handle_inheritable(hout,False);os.set_handle_inheritable(hin,False)
def stats(v):
    x=sorted(v);return {"median":x[len(x)//2],"p95":x[int(len(x)*.95)]}
ROW=re.compile(r"FRACTIONAL_INTEGER_CONTROL fixture=(\S+) dpr=(\S+) index=(\d+) offset_css=(\S+) exact_pixels=(\S+) exact_band_work=(\S+) old_us=(\d+) candidate_us=(\d+)")
FRAC=re.compile(r"FRACTIONAL_WORKER fixture=.*? mismatch=(\d+) bands_delta=(\d+).*? health_exact=(\w+)")
root=pathlib.Path(sys.argv[1]);groups=[]
for g,mode in enumerate(["default","same_core","same_core","default"]):
    order=["base","new","new","base"] if g%2==0 else ["new","base","base","new"]
    samples=[]
    for i,label in enumerate(order):
        log=root/f"g{g}-{i}-{label}.log"
        result=run(root/f"{label}.exe",log,mode=="same_core")
        s=log.read_text(errors="replace")
        rs=[dict(fixture=m[1],dpr=m[2],index=int(m[3]),offset=m[4],pixels=m[5]=="true",work=m[6]=="true",old=int(m[7]),worker=int(m[8])) for m in ROW.finditer(s)]
        frac=list(FRAC.finditer(s))
        assert len(rs)==72 and len(frac)==144 and all(m[1]=="0" and m[3]=="true" for m in frac) and all(r["pixels"] and r["work"] for r in rs),s[-4000:]
        assert result["exit_code"]==0 or "integer band median regression" in s or "integer band p95 regression" in s,s[-4000:]
        old=stats([r["old"] for r in rs]);worker=stats([r["worker"] for r in rs])
        stages={}
        for f in sorted(set(r["fixture"] for r in rs)):
            for heat in ["cold","warm"]:
                subset=[r for r in rs if r["fixture"]==f and (r["index"]<3)==(heat=="cold")]
                stages[f+"_"+heat]={"direct_us":sum(r["old"] for r in subset),"worker_us":sum(r["worker"] for r in subset)}
        result.update(label=label,mode=mode,old=old,worker=worker,median_ratio=worker["median"]/old["median"],p95_ratio=worker["p95"]/old["p95"],stages=stages,rows=rs)
        samples.append(result)
        print(json.dumps({k:v for k,v in result.items() if k!="rows"}),flush=True)
    gs={"group":g,"mode":mode,"samples":samples}
    for field in ["median_ratio","p95_ratio","wall_ms","cpu_ms"]:
        b=statistics.median(r[field] for r in samples if r["label"]=="base")
        n=statistics.median(r[field] for r in samples if r["label"]=="new")
        gs[field]={"base":b,"new":n,"delta":n-b}
    groups.append(gs)
    print("WINDOWS_PAIR_GROUP "+json.dumps({k:v for k,v in gs.items() if k!="samples"}),flush=True)
(root/"paired-summary.json").write_text(json.dumps({"groups":groups,"exact_controls":16*72,"exact_fractional_matrix":16*144},indent=2))
