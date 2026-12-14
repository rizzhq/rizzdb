import subprocess, sys, time, os, signal, shutil, psycopg
BIN = __import__("os").environ.get("RIZZDB_SERVER", "target/debug/rizzdb-server")
PORT=55432
_lk=None
def start(data, storage="row", fresh=True, extra=()):
    global _lk
    if _lk is None:
        import fcntl
        _lk=open("/tmp/audit-d2/port.lock","w"); fcntl.flock(_lk, fcntl.LOCK_EX)
    subprocess.run(["pkill","-9","-f","rizzdb-server.*--listen 127.0.0.1:55432"]); time.sleep(0.3)
    if fresh and os.path.exists(data): shutil.rmtree(data)
    os.makedirs(data, exist_ok=True)
    log=open(data+".log","a")
    p=subprocess.Popen(["prlimit","--as=6000000000",BIN,"--data",data,"--listen",f"127.0.0.1:{PORT}","--storage",storage,"--password","pw",*extra],stdout=log,stderr=log)
    for _ in range(200):
        try:
            c=connect(); c.close(); return p
        except Exception: time.sleep(0.1)
        if p.poll() is not None: raise RuntimeError("server died: "+open(data+".log").read()[-2000:])
    raise RuntimeError("no start")
def connect(autocommit=True):
    return psycopg.connect(host="127.0.0.1",port=PORT,user="rizzdb",password="pw",dbname="rizzdb",autocommit=autocommit,connect_timeout=5)
def stop(p, hard=False):
    if hard: p.send_signal(signal.SIGKILL)
    else: p.terminate()
    try: p.wait(20)
    except Exception: p.kill(); p.wait()

import atexit
def _cleanup():
    subprocess.run(["pkill","-9","-f","rizzdb-server.*--listen 127.0.0.1:55432"])
atexit.register(_cleanup)
