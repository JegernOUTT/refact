"""Run inside a private mount, network, IPC, and PID namespace only."""
import ctypes
from http.client import HTTPConnection
import json
import os
import re
import signal
import struct
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

GUI_LIBS = ("libX11.so.6", "libXi.so.6", "libXtst.so.6", "libxkbcommon.so.0")
VALUE = "refact-cua-ok"


def info(pid):
    status = Path(f"/proc/{pid}/status").read_text()
    return {k: int(v) for k, v in re.findall(r'^(VmRSS|PPid):\s+(\d+)', status, re.M)}


def memory(pid):
    text = Path(f'/proc/{pid}/smaps_rollup').read_text()
    fields = {k:int(v) for k,v in re.findall(r'^(Rss|Pss|Private_Clean|Private_Dirty):\s+(\d+)', text, re.M)}
    return dict(rss=fields['Rss'], pss=fields['Pss'], private=fields['Private_Clean']+fields['Private_Dirty'])


def mapped(pid):
    m = Path(f"/proc/{pid}/maps").read_text()
    return sorted(lib for lib in GUI_LIBS if lib.split('.so')[0] + '.so' in m or lib.split('.so')[0] + '-' in m)


def http(port, path='/build_info'):
    conn = HTTPConnection('127.0.0.1', port, timeout=7)
    try:
        conn.request('GET' if path == '/build_info' else 'POST', path)
        resp = conn.getresponse()
        data = resp.read()
        assert resp.status == 200, (resp.status, data[:160])
        if path == '/build_info':
            result = json.loads(data)
            assert result['version'] and result['commit'], result
            return result
    finally:
        conn.close()


def kernel(binary):
    def frame(data):
        encoded = json.dumps(data).encode()
        return struct.pack('<I', len(encoded)) + encoded
    commands = frame({'Configure': {'project_root':os.getcwd(), 'env':{}, 'capture_dir':None}})
    commands += frame({'Feed':{'run_id':'probe','globals':[], 'code':'6 * 7',
                             'limits':{'max_memory_bytes':134217728,'max_compute_ms':1000}}})
    raw = sp.run([binary, '--python-worker'], input=commands, stdout=sp.PIPE, check=True, timeout=15).stdout
    events = []
    while raw:
        size, = struct.unpack('<I', raw[:4])
        events.append(json.loads(raw[4:size+4]))
        raw = raw[size+4:]
    assert 'Ready' in events[0] and events[-1]['Completed']['value'] == 42, events
    assert events[-1]['Completed']['run_id'] == 'probe'


def drive(binary, action, port, proc):
    def receive(event):
        raw = proc.stdout.readline()
        assert raw, ('EOF before report', event, proc.poll())
        obj = json.loads(raw)
        print('trace', binary, action, json.dumps(obj), flush=True)
        assert obj['event'] == event, (event, obj)
        return obj

    def request(key, op):
        proc.stdin.write(f'{key} {op}\n'.encode())
        proc.stdin.flush()

    def check_worker(pid):
        assert info(pid)['PPid'] == proc.pid
        assert os.path.samefile(f'/proc/{pid}/exe', binary)
        assert b'--desktop-spike-worker' in Path(f'/proc/{pid}/cmdline').read_bytes().split(b'\0')

    def exercise(key, op):
        request(key, op)
        worker = receive('worker')['pid']
        if op == 'headless':
            assert 'libX11' in receive('unavailable')['reason']
            return worker, None
        obs = receive('observed')
        assert obs['pid_only_denied'] is True and obs['other_window_denied'] is True
        assert sorted(obs['labels']) == ['Approve', 'Name', 'Reject'], obs
        assert obs['png_bytes'] > 100 and obs['snapshot'] and obs['width'] > 0 and obs['height'] > 0
        check_worker(worker)
        assert mapped(worker) == sorted(GUI_LIBS), mapped(worker)
        assert not mapped(proc.pid)
        child_rss = info(worker)['VmRSS']
        obj = receive('readback')
        assert obj['entry'] == obs['entry'] and obj['snapshot'] != obs['snapshot'] and obj['snapshot']
        assert obj['value'] == VALUE and obj['route'] == 'accessibility', obj
        print('worker_kib', binary, json.dumps(memory(worker)), flush=True)
        request(key, 'proceed')
        assert receive('dispatched')['action'] == 'click'
        commit = receive('fixture_exit')
        assert commit['value'] == VALUE and commit['status'] == 0
        if op == 'hold':
            check_worker(worker)
            os.kill(worker, signal.SIGKILL)
            lost = receive('effect_unknown')
            assert lost['retry_safe'] is False and lost['signal'] == signal.SIGKILL, lost
        else:
            assert receive('click_reply')['route'] == 'accessibility'
        assert not Path(f'/proc/{worker}').exists(), 'worker not reaped'
        return worker, child_rss

    worker, child_rss = exercise('first', action)
    if action == 'hold':
        assert http(port)['version'] and proc.poll() is None
        request('first', 'hold')
        assert receive('replay_refused')['id'] == 'first'
        new_worker, _ = exercise('new-request', 'click')
        assert new_worker != worker
    proc.stdin.close()
    receive('probe_finished')
    assert not Path(f'/proc/{worker}').exists()
    return child_rss


def run_case(binary, action):
    signal.alarm(100)
    with tempfile.TemporaryDirectory() as folder:
        prior = os.getcwd()
        os.chdir(folder)
        root = Path(folder)
        home = root / 'home'
        home.mkdir(mode=0o700)
        repo = root / 'empty'
        repo.mkdir()
        env = dict(os.environ, HOME=str(home), REFACT_TOKIO_WORKER_THREADS='4',
                   REFACT_CUA_TEST='isolated', DO_NOT_TRACK='1', CUA_DRIVER_RS_TELEMETRY_ENABLED='false')
        if action=='startup':
            kernel(binary)
            h = sp.run([binary,'--help'], stdout=sp.PIPE, check=True, timeout=15,env=env)
            assert b'--' in h.stdout
            # Real worker/CLI entry point, not the special desktop test controller.
            port = 17865
            args = (['worker'] if binary.endswith('/refact') else []) + [
                '--http-port',str(port),'--workspace-folder',str(repo),'--no-scheduler','--logs-stderr']
        else:
            args = ['--desktop-spike']
        with open('stderr','w+b') as err:
            p = sp.Popen([binary,*args],cwd=repo,env=env,stdin=sp.PIPE,stdout=sp.PIPE,stderr=err)
            try:
                if action=='startup':
                    until = time.monotonic()+25
                    while True:
                        assert p.poll() is None, p.returncode
                        try:
                            version = http(port)
                            break
                        except ConnectionRefusedError:
                            if time.monotonic() >= until:
                                raise
                            time.sleep(.05)
                else:
                    while True:
                        line = p.stdout.readline()
                        assert line, ('engine exited',p.poll())
                        m = re.fullmatch(rb'UI: http://127\.0\.0\.1:(\d+)/\n',line)
                        if m:
                            port = int(m.group(1))
                            break
                    version = http(port)
                assert os.path.samefile(f'/proc/{p.pid}/exe',binary) and not mapped(p.pid)
                rss = info(p.pid)['VmRSS']
                if action == 'startup':
                    time.sleep(2)  # Sampling offset after the first successful HTTP response.
                    print('idle_kib', binary, json.dumps(memory(p.pid)), flush=True)
                child = None if action=='startup' else drive(binary,action,port,p)
                assert http(port) == version and p.poll() is None and not mapped(p.pid)
                http(port,'/v1/graceful-shutdown')
                assert p.wait(timeout=30)==0
                assert not p.stdout.read().strip(), 'unexpected output after final event'
                print('PASS', json.dumps(dict(binary=binary,case=action,pid=p.pid,build=version['version'],
                    ready_rss_kib=rss, worker_rss_kib=child, python=42 if action=='startup' else None,
                    http_before=200,http_after=200,exit=p.returncode)),flush=True)
            finally:
                if p.poll() is None:
                    p.kill()
                    p.wait(timeout=5)
                if sys.exc_info()[0]:
                    err.seek(0)
                    print('diagnostics:',err.read().decode(errors='replace')[-2300:],file=sys.stderr)
                os.chdir(prior)
    signal.alarm(0)


def main():
    assert __debug__ and Path('/run/refact-cua-fixture').read_text().strip()=='private-xvfb'
    assert not Path('/dev/uinput').exists()
    assert sys.argv[1] in ('base','headless','x11')
    if sys.argv[1]=='x11':
        assert os.environ['DISPLAY']==':97'
        cases = ['click','hold']
    else:
        assert 'DISPLAY' not in os.environ and 'WAYLAND_DISPLAY' not in os.environ
        for lib in GUI_LIBS:
            try:
                ctypes.CDLL(lib)
            except OSError as e:
                assert lib in str(e) and 'No such file or directory' in str(e), e
            else:
                raise AssertionError('unexpected library: '+lib)
        print('Absent:',*GUI_LIBS,flush=True)
        cases = ['startup']*3 if sys.argv[1]=='base' else ['startup']*3+['headless']
    for binary in ['/app/refact','/app/refact-lsp']:
        for action in cases:
            run_case(binary, action)


if __name__=='__main__':
    main()
