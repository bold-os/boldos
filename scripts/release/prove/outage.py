# In the VM: every 0.25 s, does Mes's hub answer, and is each supervised program there? Prints each change with the time.
import socket,subprocess,time,sys
def up(p):
    try: socket.create_connection(('127.0.0.1',p),0.5).close(); return True
    except OSError: return False
last=None; down=None; end=time.time()+float(sys.argv[1])
while time.time()<end:
    o=subprocess.run(['ps','-Axo','command'],capture_output=True,text=True).stdout
    n=sum(1 for l in o.split('\n') if '/components/mes/' in l); s=sum(1 for l in o.split('\n') if 's6-supervise' in l); h=up(8495); v=subprocess.run(['readlink','/Library/BoldOS/current'],capture_output=True,text=True).stdout.strip()[9:]
    k=(h,n>=11,v)
    if k!=last:
        t=time.time()
        if last and last[0] and not h: down=t
        extra=f' HUB WAS AWAY {t-down:.1f} s' if h and down else ''
        if h: down=None
        print(time.strftime('%H:%M:%S',time.gmtime(t)),f'hub={"up" if h else "DOWN"} mes_procs={n} s6={s} boldos={v}{extra}',flush=True); last=k
    time.sleep(0.25)
