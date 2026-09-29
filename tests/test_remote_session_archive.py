"""Remote session listings use the Codex index; mutations use the app-server protocol."""
import base64
from contextlib import closing
import hashlib
import json
import fcntl
import os
from pathlib import Path
import sqlite3
import socket
import subprocess
import tempfile
import threading
import unittest
import uuid

SOURCE = Path(__file__).resolve().parents[1] / 'src-tauri/src/modules/remote_codex_sessions.rs'
SCRIPT = SOURCE.read_text().split('const REMOTE_SCRIPT: &str = r#"', 1)[1].split('"#;', 1)[0]
MOCK = '''#!/usr/bin/env python3
import json, os, pathlib, sqlite3, sys
home=pathlib.Path(os.environ['CODEX_HOME'])
state_path=home/'mock-state.json'
state=json.loads(state_path.read_text())
log=home/'mock-calls.jsonl'
def save(): state_path.write_text(json.dumps(state))
def sync_index(t):
    with sqlite3.connect(home/'state_5.sqlite') as db:
        db.execute('INSERT OR REPLACE INTO threads(id,rollout_path,name,title,cwd,updated_at,source,archived,has_user_event,preview) VALUES (?,?,?,?,?,?,?,?,?,?)',
                   (t['id'],state.get('wrongIndexPath') or t['path'],t.get('name'),t.get('name') or t['id'],t.get('cwd'),t['updatedAt'],json.dumps(t['source']),int(t['archived']),0,''))
        if t.get('attachedThreadParentId') and not state.get('dropAttachment'):
            db.execute('UPDATE threads SET attached_thread_parent_id=? WHERE id=?',(t['attachedThreadParentId'],t['id']))
def reply(id, result=None, error=None):
    print(json.dumps({'id':id,'error':{'message':error}} if error else {'id':id,'result':result or {}}),flush=True)
for line in sys.stdin:
    req=json.loads(line)
    if 'id' not in req: continue
    method=req['method']; p=req.get('params') or {}
    with log.open('a') as out: out.write(json.dumps({'method':method,'params':p})+'\\n')
    rid=req['id']
    if method=='initialize': reply(rid,{'capabilities':{}})
    elif method=='thread/list':
        rows=[v for v in state['threads'].values() if v['archived']==p.get('archived') and not v.get('hiddenFromList')]
        ancestor=p.get('ancestorThreadId')
        if ancestor:
            def descendant(t):
                parent=t.get('parentThreadId'); seen=set()
                while parent and parent not in seen:
                    if parent==ancestor: return True
                    seen.add(parent); parent=state['threads'].get(parent,{}).get('parentThreadId')
                return False
            rows=[v for v in rows if descendant(v)]
        rows.sort(key=lambda v:v['updatedAt'],reverse=True)
        offset=int(p.get('cursor') or 0); page=rows[offset:offset+2]
        reply(rid,{'data':page,'nextCursor':str(offset+2) if offset+2<len(rows) else None})
    elif method=='thread/read':
        if state.get('unloaded'): reply(rid,error='thread not loaded: '+p['threadId']); continue
        t=state['threads'].get(p['threadId'])
        reply(rid,{'thread':t} if t else None, None if t else 'thread missing')
    elif method=='thread/delete':
        if state.get('disconnect'): sys.exit(1)
        if state.get('appendOnDelete'):
            with open(state.pop('appendOnDelete'),'a') as stream: stream.write('{}\\n')
        if state.get('deleteError') or p['threadId'] in state.get('deleteErrorIds',[]): reply(rid,error='forced delete failure'); continue
        root=p['threadId']; selected={root}; changed=True
        while changed:
            changed=False
            for sid,t in list(state['threads'].items()):
                if t.get('parentThreadId') in selected and sid not in selected:
                    selected.add(sid); changed=True
        for sid in selected:
            t=state['threads'].pop(sid,None)
            if t:
                path=pathlib.Path(t['path'])
                if path.name.endswith('.jsonl.zst'): path=path.with_suffix('')
                path.unlink(missing_ok=True)
                if not state.get('keepCompressedOnDelete'): pathlib.Path(str(path)+'.zst').unlink(missing_ok=True)
                for segment in t.get('segments',[]): pathlib.Path(segment).unlink(missing_ok=True)
        save(); reply(rid)
    elif method=='thread/resume':
        if state.get('resumeError'): reply(rid,error='forced resume failure'); continue
        sid=p['threadId']; found=list(home.glob('**/rollout-'+sid+'.jsonl'))
        found=[f for f in found if f.relative_to(home).parts[0] in ('sessions','archived_sessions')]
        if not found: reply(rid,error='rollout missing'); continue
        path=found[0]; meta=json.loads(path.read_text().splitlines()[0])['payload']
        if str(path.resolve())!=str(pathlib.Path(p.get('path','')).resolve()): reply(rid,error='resume path mismatch'); continue
        if path.relative_to(home).parts[0]=='archived_sessions': reply(rid,error='cannot resume archived rollout'); continue
        t={'id':sid,'name':meta.get('title',sid),'cwd':meta.get('cwd','/fixture'),'updatedAt':100,'source':meta.get('source','vscode'),'parentThreadId':meta.get('parentThreadId'),'path':str(path),'archived':False,'resumed':True}
        if meta.get('attached_thread') is True: t['attachedThreadParentId']=meta.get('forked_from_id')
        state['threads'][sid]=t; save(); sync_index(t); reply(rid,{'thread':t})
    elif method=='thread/name/set':
        state['threads'][p['threadId']]['name']=p['name']; save(); sync_index(state['threads'][p['threadId']]); reply(rid)
    elif method=='thread/archive':
        selected={p['threadId']}; changed=True
        while changed:
            changed=False
            for sid,t in state['threads'].items():
                if t.get('parentThreadId') in selected and sid not in selected: selected.add(sid); changed=True
        for sid in selected:
            t=state['threads'][sid]; t['archived']=True
            path=pathlib.Path(t['path'])
            if path.relative_to(home).parts[0]=='sessions':
                target=home/'archived_sessions'/path.relative_to(home/'sessions'); target.parent.mkdir(parents=True,exist_ok=True); path.rename(target); t['path']=str(target)
        save()
        for sid in selected: sync_index(state['threads'][sid])
        reply(rid)
    elif method=='thread/unarchive':
        sid=p['threadId']; t=state['threads'].get(sid)
        if t and t.get('resumed') and not t['archived']: reply(rid,error='active writer refuses unarchive'); continue
        if t: path=pathlib.Path(t['path'])
        else:
            found=list((home/'archived_sessions').glob('**/rollout-'+sid+'.jsonl'))
            if not found: reply(rid,error='archived rollout missing'); continue
            path=found[0]
        if path.relative_to(home).parts[0]=='archived_sessions':
            target=home/'sessions'/path.relative_to(home/'archived_sessions'); target.parent.mkdir(parents=True,exist_ok=True); path.rename(target); path=target
        if not t: t={'id':sid,'name':sid,'cwd':'/fixture','updatedAt':100,'source':'vscode','parentThreadId':None,'resumed':False}
        t['archived']=False; t['path']=str(path); state['threads'][sid]=t; save(); sync_index(t); reply(rid,{'thread':t})
    else: reply(rid,error='unexpected method '+method)
'''

class RemoteFixture(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir='/tmp')
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        bindir = self.home / 'bin'; bindir.mkdir()
        codex = bindir / 'codex'; codex.write_text(MOCK); codex.chmod(0o755)
        self.env = dict(os.environ, HOME=str(self.home), PATH=str(bindir) + os.pathsep + os.environ.get('PATH',''))
        self.state = {'threads':{}}
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db, db:
            db.execute('CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, name TEXT, title TEXT, cwd TEXT, updated_at INTEGER, source TEXT, archived INTEGER, has_user_event INTEGER, preview TEXT)')
        self.save()
    def save(self): (self.home/'mock-state.json').write_text(json.dumps(self.state))
    def add(self, *, archived=False, source='vscode', parent=None, title=None, hidden=False):
        sid = str(uuid.uuid4())
        if parent and source == 'vscode': source={'subAgent':{'thread_spawn':{'parent_thread_id':parent}}}
        folder = self.home / ('archived_sessions' if archived else 'sessions') / '2026/09/28'; folder.mkdir(parents=True,exist_ok=True)
        path = folder / f'rollout-{sid}.jsonl'
        path.write_text(json.dumps({'type':'session_meta','payload':{'id':sid,'title':title or sid,'source':source,'parentThreadId':parent}})+'\n')
        self.state['threads'][sid]={'id':sid,'name':title or sid,'cwd':'/fixture','updatedAt':len(self.state['threads'])+100,'source':source,'parentThreadId':parent,'path':str(path),'archived':archived,'hiddenFromList':hidden}
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db, db:
            db.execute('INSERT INTO threads VALUES (?,?,?,?,?,?,?,?,?,?)',(sid,str(path),title or sid,title or sid,'/fixture',len(self.state['threads'])+99,json.dumps(source),int(archived),0,''))
        self.save()
        return sid,path
    def run_action(self,action,sid=None,**kwargs):
        request={'codex_home':str(kwargs.pop('codex_home',self.home)),'action':action,**kwargs}
        if sid and action=='trash': request['ids']=[sid]
        elif sid: request['id']=sid
        result=subprocess.run(['python3','-c',SCRIPT],input=json.dumps(request),text=True,capture_output=True,env=self.env,timeout=20,check=True)
        return json.loads(result.stdout)
    def trash_session_ids(self,root):
        rows=self.run_action('listTrash')['result']
        return set(next(row['sessionIds'] for row in rows if row['id']==root))
    def calls(self):
        path=self.home/'mock-calls.jsonl'
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def start_shared_server(self, sid, *, bad_handshake=False, delete_error=False, missing_result=False, ping_fragmented=False):
        control=self.home/'app-server-control'; control.mkdir()
        endpoint=control/'app-server-control.sock'
        listener=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); listener.bind(str(endpoint)); listener.listen()
        stopped=threading.Event(); clients=[]; workers=[]
        self.events=[]
        def send_frame(conn, value):
            payload=json.dumps(value,separators=(',',':')).encode()
            head=bytearray([0x81])
            if len(payload)<126: head.append(len(payload))
            elif len(payload)<65536: head.extend((126).to_bytes(1,'big')+len(payload).to_bytes(2,'big'))
            else: head.extend((127).to_bytes(1,'big')+len(payload).to_bytes(8,'big'))
            conn.sendall(head+payload)
        def receive_frame(conn):
            def exact(size):
                data=bytearray()
                while len(data)<size:
                    part=conn.recv(size-len(data))
                    if not part: return None
                    data.extend(part)
                return bytes(data)
            first=exact(2)
            if first is None: return None
            opcode=first[0]&15
            size=first[1]&127
            if size==126:
                extended=exact(2)
                if extended is None: return None
                size=int.from_bytes(extended,'big')
            elif size==127:
                extended=exact(8)
                if extended is None: return None
                size=int.from_bytes(extended,'big')
            mask=exact(4) if first[1]&128 else None
            if first[1]&128 and mask is None: return None
            payload=exact(size)
            if payload is None: return None
            if mask: payload=bytearray(b^mask[i%4] for i,b in enumerate(payload))
            if opcode in (8,9,10): return {'__control__':True}
            return json.loads(payload.decode())
        def serve_client(conn):
            clients.append(conn); conn.settimeout(4)
            try:
                data=bytearray()
                while b'\r\n\r\n' not in data:
                    part=conn.recv(1)
                    if not part: return
                    data.extend(part)
                headers={line.split(':',1)[0].lower():line.split(':',1)[1].strip() for line in data.decode().split('\r\n')[1:] if ':' in line}
                if bad_handshake:
                    conn.sendall(b'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: invalid\r\n\r\n'); return
                accept=base64.b64encode(hashlib.sha1((headers['sec-websocket-key']+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').encode()).digest()).decode()
                conn.sendall(('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: '+accept+'\r\n\r\n').encode())
                while not stopped.is_set():
                    try: request=receive_frame(conn)
                    except socket.timeout: continue
                    if request is None: return
                    if request.get('__control__'): continue
                    if 'id' not in request:
                        self.events.append(request); continue
                    method=request['method']; rid=request['id']
                    if method=='initialize': result={}
                    elif method=='thread/read': result={'thread':dict(self.state['threads'][sid],id=sid)}
                    elif method=='thread/delete':
                        if delete_error: send_frame(conn,{'id':rid,'error':{'message':'shared delete failed'}}); continue
                        if missing_result: send_frame(conn,{'id':rid}); continue
                        path=Path(self.state['threads'][sid]['path']); path.unlink()
                        event={'method':'thread/deleted','params':{'threadId':sid}}
                        self.events.append(event)
                        for observer in list(clients):
                            try: send_frame(observer,event)
                            except OSError: pass
                        result={}
                    else: send_frame(conn,{'id':rid,'error':{'message':'unexpected '+method}}); continue
                    response={'id':rid,'result':result}
                    if ping_fragmented and method=='initialize':
                        conn.sendall(bytes([0x89,1])+b'!')
                        payload=json.dumps(response,separators=(',',':')).encode(); half=len(payload)//2
                        conn.sendall(bytes([0x01,half])+payload[:half]+bytes([0x80,len(payload)-half])+payload[half:])
                    else: send_frame(conn,response)
            except (OSError,KeyError,ValueError): pass
            finally:
                try: conn.close()
                except OSError: pass
        def accept_loop():
            listener.settimeout(.1)
            while not stopped.is_set():
                try: conn,_=listener.accept()
                except socket.timeout: continue
                except OSError: return
                worker=threading.Thread(target=serve_client,args=(conn,),daemon=True); workers.append(worker); worker.start()
        accept_thread=threading.Thread(target=accept_loop,daemon=True); accept_thread.start()
        def stop_fixture():
            stopped.set()
            try: listener.close()
            except OSError: pass
            for client in clients:
                try: client.close()
                except OSError: pass
            accept_thread.join(timeout=1)
            for worker in workers: worker.join(timeout=1)
        self.addCleanup(stop_fixture)
        return endpoint

    def websocket_observer(self):
        conn=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); conn.connect(str(self.home/'app-server-control'/'app-server-control.sock'))
        conn.settimeout(3)
        key=base64.b64encode(os.urandom(16)).decode()
        conn.sendall(('GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: '+key+'\r\nSec-WebSocket-Version: 13\r\n\r\n').encode())
        response=bytearray()
        while b'\r\n\r\n' not in response:
            part=conn.recv(1)
            if not part: raise EOFError('Observer handshake closed')
            response.extend(part)
        self.addCleanup(conn.close)
        return conn

class PreviewTest(RemoteFixture):
    def snapshot(self):
        return {path:(path.stat().st_mtime_ns,path.read_bytes()) for path in self.home.rglob('*') if path.is_file()}

    def test_active_archived_child_and_trash_are_read_only(self):
        from compression import zstd
        root,path=self.add()
        child,child_path=self.add(archived=True,parent=root)
        other,_=self.add()
        expected={}
        for sid,file in ((root,path),(child,child_path)):
            record={'type':'event_msg','payload':{'type':'user_message','message':sid}}
            with file.open('a') as out: out.write(json.dumps(record)+'\n')
            expected[sid]={'ok':True,'result':{'records':[record],'truncated':False}}
        child_path.with_suffix('.jsonl.zst').write_bytes(zstd.compress(child_path.read_bytes()))
        child_path.unlink()
        before=self.snapshot()
        for sid in (root,child):
            self.assertEqual(self.run_action('preview',sid),expected[sid])
        self.assertEqual(self.calls(),[])
        self.assertEqual(self.snapshot(),before)
        self.assertTrue(self.run_action('trash',root)['ok'])
        before=self.snapshot()
        for sid in (root,child):
            self.assertEqual(self.run_action('preview',sid,trashRootId=root),expected[sid])
        self.assertFalse(self.run_action('preview',other,trashRootId=root)['ok'])
        self.assertFalse(self.run_action('preview',child,trashRootId='../'+root)['ok'])
        self.assertEqual(self.snapshot(),before)

    def test_text_only_and_details_are_opt_in(self):
        sid,path=self.add()
        def response(kind,**fields): return {'type':'response_item','payload':{'type':kind,**fields}}
        def event(kind,**fields): return {'type':'event_msg','payload':{'type':kind,**fields}}
        def message(role,text): return response('message',role=role,content=[{'type':'input_text','text':text}])
        media={'type':'input_image','image_url':'private','text':'private'}
        user=message('user','<environment_context>keep</environment_context>')
        assistant=response('message',role='assistant',content=[{'type':'output_text','text':'答复'}])
        completed=event('item_completed',item={'type':'UserMessage','content':[{'type':'text','text':'question'}]})
        reply=event('item_completed',item={'type':'AgentMessage','content':[{'text':'answer'}]})
        visible=[user,assistant,event('user_message',message='ask'),event('agent_message',message='response'),completed,reply]
        extra=[message('system','system'),message('developer','instructions'),
               response('function_call',name='lookup',arguments='{}'),response('function_call_output',output='result'),
               response('custom_tool_call',name='edit',input='patch'),
               response('custom_tool_call_output',output=[{'type':'text','text':'done'}])]
        records=json.loads(json.dumps(visible+extra))
        for row in records:
            row['timestamp']='private'
            payload=row['payload']
            payload.update(images=['private'],encrypted_content='private',call_id='private')
            parts=payload.get('item',payload).get('content',payload.get('output'))
            if isinstance(parts,list):
                parts[0]['annotations']=['private']
                parts.append(media)
        records.extend([response('reasoning',summary='private'),event('agent_reasoning',message='private'),
                        event('item_completed',item={'type':'Reasoning','content':[{'text':'private'}]}),
                        response('message',role='user',content=[media])])
        with path.open('a') as out:
            for record in records: out.write(json.dumps(record)+'\n')
        self.assertEqual(self.run_action('preview',sid)['result'],{'records':visible,'truncated':False})
        self.assertEqual(self.run_action('preview',sid,details=True)['result'],{'records':visible+extra,'truncated':False})

    def test_index_metadata_and_path_must_match(self):
        sid,path=self.add()
        other,other_path=self.add()
        path.write_bytes(other_path.read_bytes())
        self.assertFalse(self.run_action('preview',sid)['ok'])
        outside=self.home/other_path.name
        outside.write_bytes(other_path.read_bytes())
        for invalid in (outside,path):
            with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db, db:
                db.execute('UPDATE threads SET rollout_path=? WHERE id=?',(str(invalid),other))
            self.assertFalse(self.run_action('preview',other)['ok'])
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db, db:
            db.execute('DELETE FROM threads WHERE id=?',(other,))
        self.assertFalse(self.run_action('preview',other)['ok'])
        self.assertEqual(self.calls(),[])

    def test_unrelated_damaged_index_row_does_not_block_preview(self):
        sid,_=self.add()
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db, db:
            db.execute('INSERT INTO threads(id) VALUES (?)',(str(uuid.uuid4()),))
        self.assertEqual(self.run_action('preview',sid)['result'],{'records':[],'truncated':False})

    def test_inherited_history_marks_preview_incomplete(self):
        sid,path=self.add()
        meta=json.loads(path.read_text())
        meta['payload']['history_base']={'thread_id':str(uuid.uuid4()),'end_byte_offset':123,'end_ordinal_exclusive':1}
        path.write_text(json.dumps(meta)+'\n')
        self.assertEqual(self.run_action('preview',sid)['result'],{'records':[],'truncated':True})

    def test_oversized_lines_and_details_do_not_hide_later_dialogue(self):
        sid,path=self.add()
        tail={'type':'event_msg','payload':{'type':'agent_message','message':'last'}}
        with path.open('a') as out:
            out.write('x'*(8*1024*1024+1)+json.dumps(tail)+'\n')
            out.write(json.dumps({'type':'response_item','payload':{'type':'function_call_output','output':'x'*(2*1024*1024)}})+'\n')
            out.write(json.dumps({'type':'event_msg','payload':{'type':'user_message','message':'答'*1500000}},ensure_ascii=False)+'\n')
            out.write(json.dumps(tail)+'\n')
        self.assertEqual(self.run_action('preview',sid,details=True)['result'],{'records':[tail],'truncated':True})

    def test_record_count_limit(self):
        sid,path=self.add()
        record={'type':'event_msg','payload':{'type':'user_message','message':'x'}}
        with path.open('a') as out: out.write((json.dumps(record)+'\n')*10001)
        result=self.run_action('preview',sid)['result']
        self.assertTrue(result['truncated'])
        self.assertEqual(len(result['records']),10000)

    def test_scan_limit_applies_after_decompression(self):
        from compression import zstd
        sid,path=self.add()
        tail={'type':'event_msg','payload':{'type':'user_message','message':'beyond limit'}}
        filler=zstd.compress(b' '*(8*1024*1024-3)+b'{}\n')
        path.with_suffix('.jsonl.zst').write_bytes(zstd.compress(path.read_bytes())+filler*32+zstd.compress(json.dumps(tail).encode()))
        path.unlink()
        self.assertEqual(self.run_action('preview',sid)['result'],{'records':[],'truncated':True})

class ProtocolTest(RemoteFixture):
    def test_batch_waits_for_a_transient_reader_then_takes_one_exclusive_lock(self):
        from unittest.mock import patch
        namespace={}
        exec(SCRIPT.split('\ntry:\n    print(json.dumps')[0],namespace)
        fd=os.open(self.home,os.O_RDONLY)
        self.addCleanup(os.close,fd)
        fcntl.flock(fd,fcntl.LOCK_SH)
        request={'codex_home':str(self.home),'action':'trash','ids':[str(uuid.uuid4()) for _ in range(2)]}
        def check_lock(p):
            with self.assertRaises(BlockingIOError): fcntl.flock(fd,fcntl.LOCK_SH|fcntl.LOCK_NB)
            return p['ids']
        namespace['main']=check_lock
        with patch('time.sleep',side_effect=lambda _:fcntl.flock(fd,fcntl.LOCK_UN)) as wait:
            self.assertEqual(namespace['locked_main'](request),request['ids'])
            wait.assert_called_once()
        fcntl.flock(fd,fcntl.LOCK_EX|fcntl.LOCK_NB)

    def test_batch_expired_before_backup_never_sends_delete(self):
        sid,path=self.add()
        result=self.run_action('trash',ids=[sid],idleSeconds=0)
        self.assertIn('timed out',result['error'])
        self.assertTrue(path.exists())
        self.assertFalse(self.calls())

    def test_slow_family_reports_progress_and_outlives_initial_budget(self):
        import contextlib, io
        from types import SimpleNamespace
        from unittest.mock import patch
        root,path=self.add()
        files={root:path}
        for _ in range(7):
            mid,rollout=self.add(parent=root)
            files[mid]=rollout
        elapsed=0
        class Server:
            def call(self,method,params):
                nonlocal elapsed
                # Each call finishes within the RPC timeout. No cascade, so every
                # surviving agent requires its own delete.
                elapsed+=16
                files[params['threadId']].unlink()
        ns={}
        exec(SCRIPT.split('\ntry:\n    print(json.dumps')[0],ns)
        ns['time']=SimpleNamespace(monotonic=lambda:elapsed,time=lambda:100)
        ns['AppServer']=lambda *a,**kw:contextlib.nullcontext(Server())
        output=io.StringIO()
        with patch.dict(os.environ,self.env),contextlib.redirect_stdout(output):
            result=ns['trash_batch'](self.home.resolve(),{'ids':[root],'idleSeconds':90})
        self.assertGreater(elapsed,90)
        self.assertEqual(result,{'trashedSessionCount':8,'failures':[]})
        self.assertGreaterEqual(output.getvalue().count('\n'),2)
        self.assertFalse(output.getvalue().strip())

    def test_batch_trash_uses_one_server_without_loading_threads(self):
        first,_=self.add()
        child,_=self.add(parent=first)
        second,_=self.add(archived=True)
        self.state['unloaded']=True; self.save()
        response=self.run_action('trash',ids=[first,second,first])
        self.assertTrue(response['ok'],response)
        self.assertEqual(response['result'],{'trashedSessionCount':3,'failures':[]})
        self.assertEqual([c['method'] for c in self.calls()],['initialize','thread/delete','thread/delete'])
        self.assertEqual({row['id'] for row in self.run_action('listTrash')['result']},{first,child,second})

    def test_batch_backup_failure_prevents_every_delete(self):
        first,path=self.add()
        second,damaged=self.add()
        damaged.write_bytes(path.read_bytes())
        response=self.run_action('trash',ids=[first,second])
        self.assertFalse(response['ok'])
        self.assertIn('ID mismatch',response['error'])
        self.assertFalse(any(c['method']=='thread/delete' for c in self.calls()))
        self.assertTrue(path.exists() and damaged.exists())
        self.assertFalse((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/first).exists())

    def test_batch_rejection_does_not_prevent_independent_deletes(self):
        first,path=self.add()
        second,other=self.add()
        self.state['deleteErrorIds']=[first]; self.save()
        result=self.run_action('trash',ids=[first,second])['result']
        self.assertEqual(result['trashedSessionCount'],1)
        self.assertEqual(len(result['failures']),1)
        self.assertIn(first,result['failures'][0])
        self.assertIn('forced delete failure',result['failures'][0])
        self.assertTrue(path.exists())
        self.assertFalse(other.exists())

    def test_batch_disconnect_keeps_uncertain_backup_and_stops(self):
        first,_=self.add()
        second,path=self.add()
        self.state['disconnect']=True; self.save()
        response=self.run_action('trash',ids=[first,second])
        self.assertIn('uncertain',response['error'])
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],[first])
        trash=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'
        self.assertTrue(json.loads((trash/first/'manifest.json').read_text())['deletionPending'])
        self.assertTrue(path.exists())
        self.assertFalse((trash/second).exists())

    def test_batch_skips_transcript_changed_after_backup(self):
        first,_=self.add()
        second,path=self.add()
        self.state['appendOnDelete']=str(path); self.save()
        result=self.run_action('trash',ids=[first,second])['result']
        self.assertEqual(result['trashedSessionCount'],1)
        self.assertIn('changed',result['failures'][0])
        self.assertTrue(path.exists())
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],[first])

    def test_readers_can_overlap_but_block_mutations(self):
        sid,path=self.add()
        descriptor=os.open(self.home,os.O_RDONLY)
        try:
            fcntl.flock(descriptor,fcntl.LOCK_SH|fcntl.LOCK_NB)
            for action in ('list','listTrash','location','readChunk','preview'):
                with self.subTest(action=action):
                    self.assertTrue(self.run_action(action,sid)['ok'])
            for action in ('trash','restore'):
                self.assertFalse(self.run_action(action,sid)['ok'])
            self.assertTrue(path.exists())
            self.assertFalse(any(c['method']=='thread/delete' for c in self.calls()))
        finally:
            os.close(descriptor)

    def test_writer_blocks_reads_and_releases_lock(self):
        descriptor=os.open(self.home,os.O_RDONLY)
        try:
            fcntl.flock(descriptor,fcntl.LOCK_EX|fcntl.LOCK_NB)
            for action in ('list','preview','trash','restore'):
                result=self.run_action(action)
                self.assertFalse(result['ok'])
                self.assertIn('占用',result['error'])
        finally:
            os.close(descriptor)
        self.assertTrue(self.run_action('list')['ok'])

    def test_list_includes_all_main_kinds_and_archive_states_without_official_listing(self):
        external,_=self.add(source='exec')
        conversation,_=self.add(source='vscode')
        archived,_=self.add(archived=True,source='exec')
        self.add(source={'subAgent':{'other':'review'}})
        result=self.run_action('list')
        self.assertTrue(result['ok'],result)
        self.assertEqual(result['result']['total'],3)
        self.assertEqual({row['id']:row['archived'] for row in result['result']['sessions']},
                         {external:False,conversation:False,archived:True})
        self.assertEqual(self.calls(),[])

    def test_unbounded_list_returns_more_than_one_thousand_main_sessions(self):
        rows=[]
        for index in range(1002):
            sid=str(uuid.uuid4())
            path=self.home/'sessions'/'2026/09/28'/f'rollout-{sid}.jsonl'
            rows.append((sid,str(path),f'Thread {index}',f'Thread {index}','/fixture',index,'"vscode"',0,0,''))
        with sqlite3.connect(self.home/'state_5.sqlite') as db:
            db.executemany('INSERT INTO threads VALUES (?,?,?,?,?,?,?,?,?,?)',rows)
        result=self.run_action('list')
        self.assertTrue(result['ok'],result)
        self.assertEqual(result['result']['total'],1002)
        self.assertEqual(len(result['result']['sessions']),1002)
        self.assertEqual(self.calls(),[])

    def test_list_includes_all_main_conversations_and_descendants_across_archive_states(self):
        older,_=self.add(title='Older main')
        current,_=self.add(title='Current main')
        child,_=self.add(parent=current,source={'subAgent':{'thread_spawn':{'parent_thread_id':current}}},hidden=True)
        grandchild,_=self.add(archived=True,parent=child,source={'subagent':{'thread_spawn':{'parent_thread_id':child}}},hidden=True)
        self.add(source={'subAgent':{'other':'orphan'}})
        response=self.run_action('list')
        self.assertTrue(response['ok'],response)
        rows=response['result']['sessions']
        self.assertEqual(response['result']['total'],2)
        self.assertEqual(rows[0]['id'],current)
        self.assertEqual({row['id']:row['parentThreadId'] for row in rows},
                         {older:None,current:None,child:current,grandchild:child})
        self.assertEqual(self.calls(),[])

    def attach(self, *edges):
        # Attached links are separate from the official spawn-edge cascade.
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db, db:
            db.execute('ALTER TABLE threads ADD COLUMN attached_thread_parent_id TEXT')
            for child,parent in edges:
                db.execute('UPDATE threads SET attached_thread_parent_id=? WHERE id=?',(parent,child))
                path=Path(self.state['threads'][child]['path'])
                meta=json.loads(path.read_text())
                meta['payload'].update(attached_thread=True,forked_from_id=parent)
                path.write_text(json.dumps(meta)+'\n')

    def test_attached_family_with_spawn_edges_and_independent_fork(self):
        root,_=self.add()
        child,_=self.add(archived=True)
        agent,_=self.add(parent=child)
        nested,_=self.add()
        leaf,_=self.add(parent=nested)
        fork,fork_path=self.add()
        self.attach((child,root),(nested,agent))
        fork_meta=json.loads(fork_path.read_text())
        fork_meta['payload']['forked_from_id']=root
        fork_path.write_text(json.dumps(fork_meta)+'\n')
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db, db:
            db.execute('ALTER TABLE threads ADD COLUMN forked_from_id TEXT')
            db.execute('UPDATE threads SET forked_from_id=? WHERE id=?',(root,fork))
        expected={root:('conversation',None),child:('attached',root),agent:('subagent',child),
                  nested:('attached',agent),leaf:('subagent',nested)}
        def hierarchy(rows):
            return {row['id']:(row['sessionKind'],row['parentThreadId']) for row in rows}
        listing=self.run_action('list')['result']
        self.assertEqual(listing['total'],2)
        self.assertEqual(hierarchy(listing['sessions']),{**expected,fork:('conversation',None)})
        result=self.run_action('trash',root)
        self.assertTrue(result['ok'],result)
        self.assertEqual(self.trash_session_ids(root),set(expected))
        self.assertTrue(fork_path.exists())
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],[nested,child,root])
        self.assertEqual(hierarchy(self.run_action('listTrash')['result']),expected)
        result=self.run_action('restore',root)
        self.assertTrue(result['ok'],result)
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/resume'],[root,child,agent,nested,leaf])
        self.assertEqual(hierarchy(self.run_action('list')['result']['sessions']),{**expected,fork:('conversation',None)})

    def test_direct_attached_trash_rejected_even_when_api_omits_parent(self):
        root,_=self.add()
        child,path=self.add()
        original=path.read_bytes()
        self.attach((child,root))
        path.write_bytes(original)  # Only the index records this attachment.
        result=self.run_action('trash',child)
        self.assertFalse(result['ok'],result)
        self.assertIn('attached',result['error'])
        self.assertTrue(path.exists())
        self.assertFalse(any(c['method']=='thread/delete' for c in self.calls()))

    def test_attached_family_backs_up_and_restores_extra_segments(self):
        from compression import zstd
        root,root_path=self.add()
        child,path=self.add()
        agent,agent_path=self.add(parent=child)
        self.attach((child,root))
        folder=self.home/'archived_sessions'
        folder.mkdir()
        segments={}
        for sid,head in ((root,root_path),(child,path),(agent,agent_path)):
            segment=folder/f'rollout-2026-09-01T12-00-00-{sid}_{uuid.uuid4()}.jsonl'
            content=head.read_bytes()+b'{"type":"old"}\n'
            segments[segment]=content
            if sid==agent:
                segment=segment.with_suffix('.jsonl.zst')
                content=zstd.compress(content)
            segment.write_bytes(content)
            self.state['threads'][sid]['segments']=[str(segment)]
        self.save()
        # A mismatched segment must block every delete, including the first child.
        conflict=next(iter(segments))
        conflict.write_bytes(path.read_bytes())
        self.assertFalse(self.run_action('trash',root)['ok'])
        self.assertFalse(any(c['method']=='thread/delete' for c in self.calls()))
        conflict.write_bytes(segments[conflict])
        result=self.run_action('trash',root)
        self.assertTrue(result['ok'],result)
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root
        for segment,content in segments.items():
            self.assertFalse(segment.exists())
            self.assertEqual((entry/'segments'/segment.relative_to(self.home)).read_bytes(),content)
        expected_bytes=sum(file.stat().st_size for file in entry.rglob('*.jsonl'))
        self.assertEqual(sum(row['sizeBytes'] for row in self.run_action('listTrash')['result']),expected_bytes)
        conflict.write_bytes(b'unrelated')
        self.assertFalse(self.run_action('restore',root)['ok'])
        self.assertEqual(conflict.read_bytes(),b'unrelated')
        self.assertFalse(root_path.exists())
        conflict.unlink()
        result=self.run_action('restore',root)
        self.assertTrue(result['ok'],result)
        for segment,content in segments.items(): self.assertEqual(segment.read_bytes(),content)

    def test_direct_attached_trash_rejected_with_metadata_only(self):
        root,_=self.add()
        child,path=self.add()
        meta=json.loads(path.read_text())
        meta['payload'].update(attached_thread=True,forked_from_id=root)
        path.write_text(json.dumps(meta)+'\n')
        result=self.run_action('trash',child)
        self.assertFalse(result['ok'],result)
        self.assertIn('attached',result['error'])
        self.assertTrue(path.exists())
        self.assertFalse(any(c['method']=='thread/delete' for c in self.calls()))

    def test_partial_attached_deletion_keeps_entire_pending_backup(self):
        root,root_path=self.add()
        child,child_path=self.add()
        nested,nested_path=self.add()
        self.attach((child,root),(nested,child))
        originals=[p.read_bytes() for p in (root_path,child_path,nested_path)]
        self.state['deleteErrorIds']=[child]; self.save()
        result=self.run_action('trash',root)
        self.assertFalse(result['ok'],result)
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],[nested,child])
        self.assertTrue(root_path.exists() and child_path.exists())
        self.assertFalse(nested_path.exists())
        self.assertTrue(self.run_action('clearTrash')['ok'])
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root
        self.assertTrue(json.loads((entry/'manifest.json').read_text())['deletionPending'])
        self.assertEqual([(entry/name).read_bytes() for name in ('rollout.jsonl',f'rollout-{child}.jsonl',f'rollout-{nested}.jsonl')],originals)

    def test_retry_partial_tree_keeps_missing_side_chat_and_finds_its_surviving_agent(self):
        from compression import zstd
        root,path=self.add()
        side,side_path=self.add()
        agent,agent_path=self.add(source={'subagent':{'other':'guardian'}})
        meta=json.loads(agent_path.read_text())
        meta['payload']['parent_thread_id']=side
        agent_path.write_text(json.dumps(meta)+'\n')
        self.attach((side,root))
        segment=path.with_name(f'rollout-{root}_{uuid.uuid4()}.jsonl')
        segment.write_bytes(path.read_bytes()+b'{}\n')
        self.state['threads'][root]['segments']=[str(segment)+'.zst']
        originals={f:f.read_bytes() for f in (path,side_path,agent_path,segment)}
        for f,content in originals.items():
            f.with_suffix('.jsonl.zst').write_bytes(zstd.compress(content))
            f.unlink()
        self.state['deleteErrorIds']=[root]; self.save()
        self.assertIn('forced delete failure',self.run_action('trash',root)['error'])
        self.assertFalse(side_path.with_suffix('.jsonl.zst').exists())
        # Real app-server removes the deleted side chat from the index as well.
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db,db:
            db.execute('DELETE FROM threads WHERE id=?',(side,))
        self.state=self.state_file()
        self.state['deleteErrorIds']=[]; self.save()
        result=self.run_action('trash',root)
        self.assertTrue(result['ok'],result)
        self.assertEqual(result['result']['trashedSessionCount'],3)
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],
                         [side,root,root,agent])
        self.assertEqual(self.trash_session_ids(root),{root,side,agent})
        self.assertTrue(self.run_action('restore',root)['ok'])
        for f,content in originals.items(): self.assertEqual(f.read_bytes(),content)

    def test_retry_refuses_changed_history_without_blocking_other_roots(self):
        root,path=self.add(title='before')
        other,other_path=self.add()
        self.state['disconnect']=True; self.save()
        self.assertIn('uncertain',self.run_action('trash',root)['error'])
        self.state['disconnect']=False; self.save()
        backup=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root/'rollout.jsonl'
        original=backup.read_bytes()
        path.write_bytes(original.replace(b'before',b'edited'))
        result=self.run_action('trash',ids=[root,other])
        self.assertTrue(result['ok'],result)
        self.assertIn(root,result['result']['failures'][0])
        self.assertEqual(result['result']['trashedSessionCount'],1)
        self.assertTrue(path.exists())
        self.assertFalse(other_path.exists())
        self.assertEqual(backup.read_bytes(),original)
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],[root,other])

    def test_retry_never_discards_retained_backup_on_preflight_or_rpc_failure(self):
        root,path=self.add()
        other,damaged=self.add()
        self.state['disconnect']=True; self.save()
        self.assertIn('uncertain',self.run_action('trash',root)['error'])
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root
        manifest=(entry/'manifest.json').read_bytes()
        self.state.update(disconnect=False,deleteErrorIds=[root]); self.save()
        damaged.write_bytes(path.read_bytes())
        self.assertIn('ID mismatch',self.run_action('trash',ids=[root,other])['error'])
        self.assertEqual((entry/'manifest.json').read_bytes(),manifest)
        self.assertIn('forced delete failure',self.run_action('trash',root)['error'])
        self.assertEqual((entry/'manifest.json').read_bytes(),manifest)
        self.assertEqual((entry/'rollout.jsonl').read_bytes(),path.read_bytes())

    def test_retry_rejects_new_descendants_and_completed_trash(self):
        root,path=self.add()
        self.state['disconnect']=True; self.save()
        self.assertIn('uncertain',self.run_action('trash',root)['error'])
        self.state['disconnect']=False
        _,child_path=self.add(parent=root)
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root
        manifest=entry/'manifest.json'
        self.assertIn('子会话',self.run_action('trash',root)['error'])
        data=json.loads(manifest.read_text())
        data['deletionPending']=False
        manifest.write_text(json.dumps(data))
        self.assertIn('废纸篓',self.run_action('trash',root)['error'])
        self.assertTrue(path.exists() and child_path.exists())
        self.assertEqual((entry/'rollout.jsonl').read_bytes(),path.read_bytes())
        self.assertEqual([c['method'] for c in self.calls()],['initialize','thread/delete'])

    def test_attached_restore_keeps_backup_if_index_loses_attachment(self):
        root,_=self.add()
        child,_=self.add()
        self.attach((child,root))
        self.state['dropAttachment']=True; self.save()
        self.assertTrue(self.run_action('trash',root)['ok'])
        result=self.run_action('restore',root)
        self.assertFalse(result['ok'],result)
        self.assertIn('attached',result['error'])
        self.assertEqual({row['id'] for row in self.run_action('listTrash')['result']},{root,child})

    def test_direct_subagent_trash_is_rejected_before_backup_or_delete(self):
        root,_=self.add()
        child,path=self.add(parent=root,source={'subAgent':{'thread_spawn':{'parent_thread_id':root}}})
        response=self.run_action('trash',child)
        self.assertFalse(response['ok'])
        self.assertIn('subagent',response['error'])
        self.assertTrue(path.exists())
        self.assertFalse((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/child).exists())
        self.assertFalse(any(call['method']=='thread/delete' for call in self.calls()))

    def test_nested_source_parent_relation_without_top_level_field(self):
        root,_=self.add()
        child,_=self.add(parent=root,source={'subagent':{'thread_spawn':{'parent_thread_id':root}}})
        self.state['threads'][child].pop('parentThreadId')
        self.save()
        result=self.run_action('list')
        self.assertTrue(result['ok'],result)
        rows={row['id']:row for row in result['result']['sessions']}
        self.assertEqual(rows[child]['parentThreadId'],root)
        self.assertEqual(result['result']['total'],1)

    def test_guardian_delete_failure_is_reported_and_backup_stays_pending(self):
        root, root_path = self.add()
        child, child_path = self.add(source={'subagent': {'other': 'guardian'}})
        meta = json.loads(child_path.read_text())
        meta['payload']['parent_thread_id'] = root
        child_path.write_text(json.dumps(meta) + '\n')
        self.state['deleteErrorIds'] = [child]
        self.save()
        response = self.run_action('trash', root)
        self.assertFalse(response['ok'])
        self.assertIn('family cleanup incomplete', response['error'])
        self.assertFalse(root_path.exists())
        self.assertTrue(child_path.exists())
        entry = self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root
        self.assertTrue(json.loads((entry/'manifest.json').read_text())['deletionPending'])
        self.assertTrue((entry/'rollout.jsonl').exists())
        self.assertTrue((entry/('rollout-'+child+'.jsonl')).exists())
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db,db:
            db.execute('DELETE FROM threads WHERE id=?',(root,))
        self.state=self.state_file()
        self.state['deleteErrorIds']=[]; self.save()
        before=self.calls()
        listing=self.run_action('list')['result']
        self.assertEqual(listing['sessions'],[])
        self.assertEqual(listing['pendingTrash'],[{'id':root,'title':root,'sessionCount':2}])
        self.assertEqual(self.run_action('listTrash')['result'],[])
        self.assertTrue(self.run_action('clearTrash')['ok'])
        self.assertEqual(self.calls(),before)
        self.assertFalse(self.run_action('trash',root)['ok'])
        self.assertEqual(self.calls(),before)
        from compression import zstd
        compressed=child_path.with_suffix('.jsonl.zst')
        original=child_path.read_bytes()
        compressed.write_bytes(zstd.compress(original+b'{}\n')); child_path.unlink()
        self.assertFalse(self.run_action('trash',root,resumeOnly=True)['ok'])
        self.assertEqual(self.calls(),before)
        self.assertTrue(json.loads((entry/'manifest.json').read_text())['deletionPending'])
        compressed.write_bytes(zstd.compress(original))
        result=self.run_action('trash',root,resumeOnly=True)
        self.assertTrue(result['ok'],result)
        self.assertEqual(result['result']['trashedSessionCount'],2)
        self.assertEqual([c['params']['threadId'] for c in self.calls()[len(before):] if c['method']=='thread/delete'],[child])
        self.assertFalse(compressed.exists())
        self.assertEqual(self.run_action('list')['result'].get('pendingTrash',[]),[])
        self.assertEqual(self.trash_session_ids(root),{root,child})
        self.assertTrue(self.run_action('restore',root)['ok'])
        self.assertTrue(root_path.exists())
        self.assertEqual(child_path.read_bytes(),original)

    def test_resume_only_cannot_delete_reappeared_root_or_create_new_backup(self):
        sid,path=self.add()
        self.assertFalse(self.run_action('trash',sid,resumeOnly=True)['ok'])
        self.assertTrue(path.exists())
        self.assertEqual(self.calls(),[])

    def test_resume_finalizes_fully_removed_tree_without_sending_another_delete(self):
        sid,path=self.add()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        manifest=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid/'manifest.json'
        data=json.loads(manifest.read_text()); data['deletionPending']=True
        manifest.write_text(json.dumps(data))
        before=self.calls()
        with closing(sqlite3.connect(self.home/'state_5.sqlite')) as db,db:
            db.execute('DELETE FROM threads WHERE id=?',(sid,))
        self.assertFalse(path.exists())
        self.assertTrue(self.run_action('trash',sid,resumeOnly=True)['ok'])
        self.assertEqual(self.calls(),before)
        self.assertFalse(json.loads(manifest.read_text())['deletionPending'])
        self.assertEqual(self.trash_session_ids(sid),{sid})

    def test_guardian_parent_from_rollout_is_listed_backed_up_and_deleted(self):
        root, root_path = self.add()
        guardian, guardian_path = self.add(source={'subagent': {'other': 'guardian'}})
        meta = json.loads(guardian_path.read_text())
        meta['payload']['parent_thread_id'] = root
        guardian_path.write_text(json.dumps(meta) + '\n')
        rows = self.run_action('list')['result']['sessions']
        self.assertEqual(next(row for row in rows if row['id'] == guardian)['parentThreadId'], root)
        response = self.run_action('trash', root)
        self.assertTrue(response['ok'], response)
        self.assertEqual(self.trash_session_ids(root), {root, guardian})
        self.assertFalse(root_path.exists())
        self.assertFalse(guardian_path.exists())
        self.assertEqual([call['params']['threadId'] for call in self.calls() if call['method'] == 'thread/delete'], [root, guardian])
        manifest = json.loads((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root/'manifest.json').read_text())
        self.assertFalse(manifest['deletionPending'])
        self.assertEqual(manifest['descendants'][0]['parentThreadId'], root)

    def test_trash_copies_descendants_then_official_delete_without_sql_mutation(self):
        root,root_path=self.add(title='Root title')
        child,child_path=self.add(parent=root,source={'subAgent':{'threadSpawn':{'parentThreadId':root}}},hidden=True)
        grand,grand_path=self.add(archived=True,parent=child,source={'subAgent':{'thread_spawn':{'parent_thread_id':child}}},hidden=True)
        sibling,sibling_path=self.add()
        response=self.run_action('trash',root)
        self.assertTrue(response['ok'],response)
        self.assertEqual(self.trash_session_ids(root),{root,child,grand})
        self.assertFalse(root_path.exists()); self.assertFalse(child_path.exists()); self.assertFalse(grand_path.exists())
        self.assertTrue(sibling_path.exists())
        manifest=json.loads((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root/'manifest.json').read_text())
        self.assertEqual({m['id'] for m in manifest['descendants']},{child,grand})
        trash=self.run_action('listTrash')['result']
        self.assertEqual({row['id'] for row in trash},{root,child,grand})
        self.assertEqual({row['id']:row['parentThreadId'] for row in trash},{root:None,child:root,grand:child})
        self.assertEqual({row['trashRootId'] for row in trash},{root})
        self.assertEqual({row['id']:row['archived'] for row in trash},{root:False,child:False,grand:True})
        self.assertEqual({row['sessionKind'] for row in trash},{'conversation','subagent'})
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],[root])
        self.assertFalse(any(c['method']=='thread/list' for c in self.calls()))
        db=sqlite3.connect(self.home/'state_5.sqlite')
        self.assertEqual({row[0] for row in db.execute('SELECT id FROM threads')},{root,child,grand,sibling})
        db.close()
        restored=self.run_action('restore',root)
        self.assertTrue(restored['ok'],restored)
        self.assertTrue(root_path.exists()); self.assertTrue(child_path.exists()); self.assertTrue(grand_path.exists())
        self.assertTrue(self.state_file()['threads'][grand]['archived'])
        self.assertTrue(any(c['method']=='thread/name/set' for c in self.calls()))
        self.assertFalse((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root).exists())

    def test_trash_uses_shared_service_and_observer_receives_delete_notification(self):
        sid,path=self.add()
        self.start_shared_server(sid,ping_fragmented=True)
        observer=self.websocket_observer()
        self.env['HOME']=str(self.home/'different-process-home')
        response=self.run_action('trash',sid)
        self.assertTrue(response['ok'],response)
        self.assertFalse(path.exists())
        self.assertFalse(self.calls())
        def exact(size):
            data=bytearray()
            while len(data)<size:
                part=observer.recv(size-len(data))
                if not part: raise EOFError('Observer notification connection closed')
                data.extend(part)
            return bytes(data)
        first=exact(2); size=first[1]&127
        if size==126: size=int.from_bytes(exact(2),'big')
        payload=exact(size)
        self.assertEqual(json.loads(payload)['method'],'thread/deleted')
        self.assertTrue(self.start_shared_endpoint_alive())

    def start_shared_endpoint_alive(self):
        conn=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
        try:
            conn.connect(str(self.home/'app-server-control'/'app-server-control.sock'))
            return True
        except OSError: return False
        finally: conn.close()

    def test_missing_or_refused_shared_socket_falls_back_to_standalone(self):
        sid,path=self.add()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        self.assertTrue(self.calls())
        sid,path=self.add()
        endpoint=self.home/'app-server-control'/'app-server-control.sock'; endpoint.parent.mkdir()
        listener=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); listener.bind(str(endpoint)); listener.close()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        self.assertTrue(self.calls())

    def test_shared_handshake_failure_does_not_fallback_or_touch_original(self):
        sid,path=self.add(); self.start_shared_server(sid,bad_handshake=True)
        response=self.run_action('trash',sid)
        self.assertFalse(response['ok'])
        self.assertIn('handshake validation failed',response['error'])
        self.assertTrue(path.exists())
        self.assertFalse((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid).exists())
        self.assertFalse(self.calls())

    def test_shared_delete_error_retains_original_and_removes_temporary_backup(self):
        sid,path=self.add(); self.start_shared_server(sid,delete_error=True)
        response=self.run_action('trash',sid)
        self.assertFalse(response['ok'])
        self.assertIn('shared delete failed',response['error'])
        self.assertIn('temporary backup removed',response['error'])
        self.assertTrue(path.exists())
        self.assertFalse((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid).exists())
        self.assertFalse(self.calls())

    def test_missing_rpc_result_is_not_counted_as_successful_deletion(self):
        sid,path=self.add(); self.start_shared_server(sid,missing_result=True)
        response=self.run_action('trash',sid)
        self.assertFalse(response['ok'])
        self.assertIn('missing result',response['error'])
        self.assertTrue(path.exists())
        self.assertFalse((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid).exists())
        self.assertFalse(self.calls())

    def state_file(self): return json.loads((self.home/'mock-state.json').read_text())

    def test_delete_failure_keeps_original_and_removes_temporary_backup(self):
        sid,path=self.add(); self.state['deleteError']=True; self.save()
        response=self.run_action('trash',sid)
        self.assertFalse(response['ok'])
        self.assertIn('forced delete failure',response['error'])
        self.assertTrue(path.exists())
        self.assertFalse((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid).exists())
        self.assertEqual(self.run_action('listTrash')['result'], [])

    def test_compressed_trash_and_restore_preserve_family(self):
        from compression import zstd
        root,root_path=self.add(title='Root fixture')
        child,child_path=self.add(archived=True,parent=root)
        originals={path:path.read_bytes() for path in (root_path,child_path)}
        for path,content in originals.items():
            compressed=path.with_suffix('.jsonl.zst')
            compressed.write_bytes(zstd.compress(content)); compressed.chmod(0o600); path.unlink()
        response=self.run_action('trash',root)
        self.assertTrue(response['ok'],response)
        self.assertEqual(self.trash_session_ids(root),{root,child})
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root
        self.assertEqual((entry/'rollout.jsonl').read_bytes(),originals[root_path])
        self.assertEqual((entry/'rollout.jsonl').stat().st_mode & 0o777,0o600)
        self.assertEqual((entry/f'rollout-{child}.jsonl').read_bytes(),originals[child_path])
        manifest=json.loads((entry/'manifest.json').read_text())
        self.assertEqual(manifest['relativePath'],root_path.relative_to(self.home).as_posix())
        self.assertEqual({row['id'] for row in self.run_action('listTrash')['result']},{root,child})
        for path in originals:
            self.assertFalse(path.exists()); self.assertFalse(path.with_suffix('.jsonl.zst').exists())
        restored=self.run_action('restore',root)
        self.assertTrue(restored['ok'],restored)
        for path,content in originals.items(): self.assertEqual(path.read_bytes(),content)
        self.assertTrue(self.state_file()['threads'][child]['archived'])
        self.assertFalse(entry.exists())
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],[root])

    def test_compressed_delete_failure_keeps_original_bytes_and_removes_backup(self):
        from compression import zstd
        sid,path=self.add()
        compressed=path.with_suffix('.jsonl.zst')
        content=zstd.compress(path.read_bytes()); compressed.write_bytes(content); path.unlink()
        self.state['deleteError']=True; self.save()
        response=self.run_action('trash',sid)
        self.assertFalse(response['ok'])
        self.assertIn('forced delete failure',response['error'])
        self.assertIn('original files unchanged',response['error'])
        self.assertEqual(compressed.read_bytes(),content)
        self.assertFalse(path.exists())
        self.assertFalse((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid).exists())
        self.assertEqual(self.run_action('listTrash')['result'],[])
        self.assertEqual([c['params']['threadId'] for c in self.calls() if c['method']=='thread/delete'],[sid])

    def test_plain_backup_wins_and_compressed_survivor_keeps_deletion_pending(self):
        from compression import zstd
        sid,path=self.add(); content=path.read_bytes()
        compressed=path.with_suffix('.jsonl.zst')
        stale=json.loads(content); stale['payload']['title']='Stale fixture'
        compressed_bytes=zstd.compress(json.dumps(stale).encode()); compressed.write_bytes(compressed_bytes)
        self.state['threads'][sid]['path']=str(compressed)
        self.state['keepCompressedOnDelete']=True; self.save()
        response=self.run_action('trash',sid)
        self.assertFalse(response['ok'])
        self.assertIn('family cleanup incomplete',response['error'])
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid
        self.assertEqual((entry/'rollout.jsonl').read_bytes(),content)
        self.assertTrue(json.loads((entry/'manifest.json').read_text())['deletionPending'])
        self.assertEqual(compressed.read_bytes(),compressed_bytes)
        self.assertEqual(self.run_action('listTrash')['result'],[])
        self.assertFalse(self.run_action('restore',sid)['ok'])

    def test_restore_rejects_a_different_compressed_sibling(self):
        from compression import zstd
        sid,path=self.add()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        compressed=path.with_suffix('.jsonl.zst')
        content=zstd.compress(json.dumps({'type':'session_meta','payload':{'id':sid,'title':'New fixture'}}).encode())
        compressed.write_bytes(content)
        response=self.run_action('restore',sid)
        self.assertFalse(response['ok'])
        self.assertIn('different content',response['error'])
        self.assertEqual(compressed.read_bytes(),content)
        self.assertFalse(path.exists())
        self.assertTrue((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid/'rollout.jsonl').exists())

    def test_trash_accepts_continuation_filename_and_rejects_wrong_root(self):
        sid,path=self.add()
        segment=str(uuid.uuid4())
        new_path=path.with_name(f'rollout-2025-01-02T03-04-05-{sid}_{segment}.jsonl')
        path.rename(new_path)
        self.state['threads'][sid]['path']=str(new_path); self.save()
        with sqlite3.connect(self.home/'state_5.sqlite') as db:
            db.execute('UPDATE threads SET rollout_path=? WHERE id=?',(str(new_path),sid))
        self.assertTrue(self.run_action('trash',sid)['ok'])
        self.assertEqual([row['id'] for row in self.run_action('listTrash')['result']],[sid])
        manifest=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid/'manifest.json'
        data=json.loads(manifest.read_text()); original=data['relativePath']
        data['relativePath']=original.replace(sid,str(uuid.uuid4())); manifest.write_text(json.dumps(data))
        self.assertFalse(self.run_action('purge',sid)['ok'])
        data['relativePath']=original; manifest.write_text(json.dumps(data))
        self.assertTrue(self.run_action('clearTrash')['ok'])
        self.assertFalse(manifest.exists())

    def test_pending_backup_is_not_trash_and_cannot_be_restored_or_purged(self):
        sid,path=self.add()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid
        manifest=entry/'manifest.json'
        data=json.loads(manifest.read_text()); data['deletionPending']=True
        manifest.write_text(json.dumps(data))
        self.assertEqual(self.run_action('listTrash')['result'],[])
        self.assertFalse(self.run_action('preview',sid,trashRootId=sid)['ok'])
        self.assertFalse(self.run_action('restore',sid)['ok'])
        self.assertTrue(self.run_action('clearTrash')['ok'])
        self.assertTrue(entry.exists())

    def test_restore_failure_preserves_backup(self):
        sid,path=self.add()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        state=self.state_file(); state['resumeError']=True
        (self.home/'mock-state.json').write_text(json.dumps(state))
        response=self.run_action('restore',sid)
        self.assertFalse(response['ok'])
        self.assertTrue(path.exists())
        self.assertTrue((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid/'rollout.jsonl').exists())

    def test_restore_checks_final_indexed_file_before_removing_backup(self):
        sid,_=self.add()
        other,other_path=self.add()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        state=self.state_file(); state['wrongIndexPath']=str(other_path)
        (self.home/'mock-state.json').write_text(json.dumps(state))
        result=self.run_action('restore',sid)
        self.assertFalse(result['ok'])
        self.assertIn('wrong session ID',result['error'])
        self.assertTrue((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid/'rollout.jsonl').exists())
        self.assertEqual(json.loads(other_path.read_text().splitlines()[0])['payload']['id'],other)

    def test_purge_only_selected_root_and_clear_trash(self):
        root,_=self.add()
        child,_=self.add(parent=root)
        sibling,_=self.add()
        self.assertTrue(self.run_action('trash',root)['ok'])
        self.assertTrue(self.run_action('trash',sibling)['ok'])
        self.assertFalse(self.run_action('purge',child)['ok'])
        before=len([call for call in self.calls() if call['method']=='thread/delete'])
        self.assertEqual(self.run_action('purge',root)['result'],{'purgedRoots':1,'purgedSessions':2})
        self.assertEqual([row['id'] for row in self.run_action('listTrash')['result']],[sibling])
        self.assertEqual(self.run_action('clearTrash')['result'],{'purgedRoots':1,'purgedSessions':1})
        self.assertEqual(self.run_action('listTrash')['result'],[])
        self.assertEqual(len([call for call in self.calls() if call['method']=='thread/delete']),before)

    def test_malformed_trash_path_blocks_purge_and_clear(self):
        sid,_=self.add()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid
        manifest=json.loads((entry/'manifest.json').read_text())
        manifest['relativePath']='sessions/../outside/rollout-'+sid+'.jsonl'
        (entry/'manifest.json').write_text(json.dumps(manifest))
        self.assertFalse(self.run_action('purge',sid)['ok'])
        self.assertFalse(self.run_action('clearTrash')['ok'])
        self.assertTrue(entry.exists())

    def test_trash_accepts_official_timestamped_rollout_paths(self):
        sid,_=self.add()
        self.assertTrue(self.run_action('trash',sid)['ok'])
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid
        manifest=json.loads((entry/'manifest.json').read_text())
        manifest['relativePath']='sessions/2026/01/02/rollout-2026-01-02T03-04-05-'+sid+'.jsonl'
        (entry/'manifest.json').write_text(json.dumps(manifest))
        result=self.run_action('listTrash')
        self.assertTrue(result['ok'],result)
        self.assertEqual([row['id'] for row in result['result']],[sid])
        manifest['relativePath']='sessions/rollout-2026-01-02T03-04-05-'+str(uuid.uuid4())+'.jsonl'
        (entry/'manifest.json').write_text(json.dumps(manifest))
        self.assertFalse(self.run_action('purge',sid)['ok'])
        self.assertTrue((entry/'rollout.jsonl').is_file())

    def test_import_stages_family_and_registers_with_official_protocol(self):
        transfer=str(uuid.uuid4())
        root=str(uuid.uuid4()); child=str(uuid.uuid4())
        members=[]
        for sid,parent,archived in ((root,None,False),(child,root,True)):
            content=(json.dumps({'type':'session_meta','payload':{'id':sid,'title':sid,'cwd':'/fixture','source':{'subAgent':{'thread_spawn':{'parent_thread_id':root}}} if parent else 'vscode','parentThreadId':parent}})+'\n').encode()
            self.assertTrue(self.run_action('importStage',sid,transferId=transfer,offset=0,totalBytes=len(content),data=base64.b64encode(content).decode())['ok'])
            members.append({'id':sid,'title':sid,'relativePath':('archived_sessions' if archived else 'sessions')+'/2026/09/28/rollout-'+sid+'.jsonl','archived':archived,'sha256':hashlib.sha256(content).hexdigest(),'sizeBytes':len(content)})
        result=self.run_action('importCommit',transferId=transfer,members=list(reversed(members)))
        self.assertTrue(result['ok'],result)
        self.assertEqual(result['result']['importedCount'],2)
        self.assertFalse((self.home/'cockpit-tools-remote-session-import'/transfer).exists())
        self.assertFalse((self.home/'cockpit-tools-remote-session-import').exists())
        self.assertTrue(self.state_file()['threads'][child]['archived'])
        calls=[call['params']['threadId'] for call in self.calls() if call['method']=='thread/resume']
        self.assertEqual(calls,[root,child])

    def test_import_archived_parent_before_active_child(self):
        transfer=str(uuid.uuid4()); root=str(uuid.uuid4()); child=str(uuid.uuid4())
        members=[]
        for sid,parent,archived in ((root,None,True),(child,root,False)):
            content=(json.dumps({'type':'session_meta','payload':{'id':sid,'parentThreadId':parent,'source':{'subAgent':{'thread_spawn':{'parent_thread_id':root}}} if parent else 'vscode'}})+'\n').encode()
            self.assertTrue(self.run_action('importStage',sid,transferId=transfer,offset=0,totalBytes=len(content),data=base64.b64encode(content).decode())['ok'])
            members.append({'id':sid,'title':sid,'relativePath':('archived_sessions' if archived else 'sessions')+'/2026/09/28/rollout-'+sid+'.jsonl','archived':archived,'sha256':hashlib.sha256(content).hexdigest(),'sizeBytes':len(content)})
        result=self.run_action('importCommit',transferId=transfer,members=list(reversed(members)))
        self.assertTrue(result['ok'],result)
        threads=self.state_file()['threads']
        self.assertTrue(threads[root]['archived'])
        self.assertFalse(threads[child]['archived'])
        calls=self.calls()
        self.assertLess(next(i for i,c in enumerate(calls) if c['method']=='thread/archive' and c['params']['threadId']==root),next(i for i,c in enumerate(calls) if c['method']=='thread/resume' and c['params']['threadId']==child))

    def test_import_rejects_existing_id_and_malformed_path(self):
        existing,_=self.add()
        transfer=str(uuid.uuid4())
        content=(json.dumps({'type':'session_meta','payload':{'id':existing}})+'\n').encode()
        self.assertTrue(self.run_action('importStage',existing,transferId=transfer,offset=0,totalBytes=len(content),data=base64.b64encode(content).decode())['ok'])
        member={'id':existing,'title':existing,'relativePath':'sessions/2026/09/28/rollout-'+existing+'.jsonl','archived':False,'sha256':hashlib.sha256(content).hexdigest(),'sizeBytes':len(content)}
        self.assertFalse(self.run_action('importCommit',transferId=transfer,members=[member])['ok'])
        member['id']=str(uuid.uuid4())
        member['relativePath']='sessions/../outside/rollout-'+member['id']+'.jsonl'
        self.assertFalse(self.run_action('importCommit',transferId=transfer,members=[member])['ok'])
        self.assertTrue(self.run_action('importAbort',transferId=transfer)['ok'])
        self.assertFalse((self.home/'cockpit-tools-remote-session-import'/transfer).exists())
        self.assertFalse((self.home/'cockpit-tools-remote-session-import').exists())

    def test_import_rejects_bad_checksum_and_file_metadata_id(self):
        actual=str(uuid.uuid4()); requested=str(uuid.uuid4()); transfer=str(uuid.uuid4())
        content=(json.dumps({'type':'session_meta','payload':{'id':actual}})+'\n').encode()
        self.assertTrue(self.run_action('importStage',requested,transferId=transfer,offset=0,totalBytes=len(content),data=base64.b64encode(content).decode())['ok'])
        member={'id':requested,'title':requested,'relativePath':'sessions/2026/09/28/rollout-'+requested+'.jsonl','archived':False,'sha256':'0'*64,'sizeBytes':len(content)}
        bad_hash=self.run_action('importCommit',transferId=transfer,members=[member])
        self.assertFalse(bad_hash['ok'])
        self.assertIn('checksum',bad_hash['error'])
        member['sha256']=hashlib.sha256(content).hexdigest()
        bad_id=self.run_action('importCommit',transferId=transfer,members=[member])
        self.assertFalse(bad_id['ok'])
        self.assertIn('session ID mismatch',bad_id['error'])
        self.assertFalse((self.home/'sessions/2026/09/28'/f'rollout-{requested}.jsonl').exists())
        self.assertTrue(self.run_action('importAbort',transferId=transfer)['ok'])

    def test_restore_retry_uses_each_member_path_and_reconciles_mixed_archive(self):
        root,root_path=self.add(title='Parent')
        child,child_path=self.add(parent=root,title='Child')
        self.assertTrue(self.run_action('trash',root)['ok'])
        state=self.state_file(); state['resumeError']=True
        (self.home/'mock-state.json').write_text(json.dumps(state))
        failed=self.run_action('restore',root)
        self.assertFalse(failed['ok'])
        self.assertTrue(root_path.exists()); self.assertTrue(child_path.exists())
        self.assertTrue((self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/root/'rollout.jsonl').exists())
        state=self.state_file(); state.pop('resumeError')
        (self.home/'mock-state.json').write_text(json.dumps(state))
        restored=self.run_action('restore',root)
        self.assertTrue(restored['ok'],restored)
        threads=self.state_file()['threads']
        self.assertFalse(threads[root]['archived'])
        self.assertFalse(threads[child]['archived'])
        resume=[c for c in self.calls() if c['method']=='thread/resume']
        self.assertEqual({c['params']['threadId']:Path(c['params']['path']) for c in resume},{root:root_path.resolve(),child:child_path.resolve()})

    def test_archived_parent_processed_before_active_child(self):
        root,_=self.add(archived=True,title='Parent')
        child,_=self.add(parent=root,title='Child')
        self.assertTrue(self.run_action('trash',root)['ok'])
        result=self.run_action('restore',root)
        self.assertTrue(result['ok'],result)
        threads=self.state_file()['threads']
        self.assertTrue(threads[root]['archived'])
        self.assertFalse(threads[child]['archived'])
        calls=self.calls()
        self.assertLess(next(i for i,c in enumerate(calls) if c['method']=='thread/archive' and c['params']['threadId']==root),next(i for i,c in enumerate(calls) if c['method']=='thread/resume' and c['params']['threadId']==child))
        self.assertFalse(any(c['method']=='thread/unarchive' and c['params']['threadId']==child for c in calls))

    def test_legacy_manifest_restores_without_database_writes(self):
        sid,path=self.add(archived=True)
        content=path.read_bytes(); path.unlink()
        self.state['threads'].pop(sid); self.save()
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/sid; entry.mkdir(parents=True)
        (entry/'rollout.jsonl').write_bytes(content)
        (entry/'manifest.json').write_text(json.dumps({'id':sid,'title':'legacy','archived':True,'deletedAt':100,'relativePath':path.relative_to(self.home).as_posix(),'dbName':'state_5.sqlite','dbRows':{'threads':[{'id':sid}]},'dbEdges':[],'descendants':[]}))
        result=self.run_action('restore',sid)
        self.assertTrue(result['ok'],result)
        self.assertEqual(path.read_bytes(),content)
        self.assertTrue(self.state_file()['threads'][sid]['archived'])
        db=sqlite3.connect(self.home/'state_5.sqlite')
        self.assertEqual(db.execute('SELECT archived FROM threads WHERE id=?',(sid,)).fetchone(),(1,))
        db.close()

    def test_legacy_child_manifest_cannot_be_restored_directly(self):
        root,_=self.add()
        child,path=self.add(parent=root,source={'subagent':{'thread_spawn':{'parent_thread_id':root}}})
        content=path.read_bytes(); path.unlink()
        self.state['threads'].pop(child); self.save()
        entry=self.home/'.antigravity_cockpit'/'cockpit-tools-codex-session-trash'/child; entry.mkdir(parents=True)
        (entry/'rollout.jsonl').write_bytes(content)
        (entry/'manifest.json').write_text(json.dumps({'id':child,'title':'legacy child','archived':False,'deletedAt':100,'relativePath':path.relative_to(self.home).as_posix(),'descendants':[]}))
        result=self.run_action('restore',child)
        self.assertFalse(result['ok'])
        self.assertIn('subagent',result['error'])
        purged=self.run_action('purge',child)
        self.assertFalse(purged['ok'])
        self.assertIn('subagent',purged['error'])
        self.assertFalse(path.exists())
        self.assertTrue((entry/'rollout.jsonl').exists())

    def test_read_chunk_and_location_preserve_raw_rollout(self):
        sid,path=self.add()
        self.assertEqual(self.run_action('location',sid)['result']['path'],str(path.resolve()))
        chunk=self.run_action('readChunk',sid)['result']
        self.assertEqual(chunk['totalBytes'],path.stat().st_size)
        self.assertEqual(base64.b64decode(chunk['data']),path.read_bytes())

    def test_stale_rollout_does_not_hide_indexed_sessions(self):
        sid,path=self.add()
        path.unlink()
        result=self.run_action('list')
        self.assertTrue(result['ok'],result)
        self.assertEqual(result['result']['sessions'][0]['id'],sid)
        self.assertEqual(result['result']['sessions'][0]['sizeBytes'],0)
        self.assertEqual(self.calls(),[])

    def test_compressed_metadata_preserves_family_without_hiding_other_sessions(self):
        from compression import zstd
        root,root_path=self.add()
        child,child_path=self.add(parent=root,source={'subagent':{'other':'guardian'}})
        missing,missing_path=self.add(source={'subagent':{'other':'guardian'}})
        corrupt,corrupt_path=self.add(source={'subagent':{'other':'guardian'}})
        compressed={}
        for path in (root_path,child_path):
            target=path.with_suffix('.jsonl.zst')
            compressed[target]=zstd.compress(path.read_bytes())
            target.write_bytes(compressed[target]); path.unlink()
        missing_path.unlink(); corrupt_path.unlink()
        corrupt_path.with_suffix('.jsonl.zst').write_bytes(b'invalid zstd')
        index_before=(self.home/'state_5.sqlite').read_bytes()
        result=self.run_action('list')
        self.assertTrue(result['ok'],result)
        rows={row['id']:row for row in result['result']['sessions']}
        self.assertEqual(set(rows),{root,child})
        self.assertEqual(rows[child]['parentThreadId'],root)
        self.assertEqual(rows[root]['sizeBytes'],len(compressed[root_path.with_suffix('.jsonl.zst')]))
        self.assertEqual(set(self.run_action('existingIds')['result']),{root,child,missing,corrupt})
        self.assertEqual(self.calls(),[])
        self.assertFalse(root_path.exists()); self.assertFalse(child_path.exists())
        self.assertEqual({path:path.read_bytes() for path in compressed},compressed)
        self.assertEqual((self.home/'state_5.sqlite').read_bytes(),index_before)

    def test_compressed_orphan_is_discovered_and_plain_metadata_takes_precedence(self):
        from compression import zstd
        root,_=self.add()
        child,path=self.add(parent=root,source={'subagent':{'other':'guardian'}})
        stale=json.loads(path.read_text())
        stale['payload']['parentThreadId']=str(uuid.uuid4())
        path.with_suffix('.jsonl.zst').write_bytes(zstd.compress(json.dumps(stale).encode()))
        orphan,orphan_path=self.add()
        orphan_path.with_suffix('.jsonl.zst').write_bytes(zstd.compress(orphan_path.read_bytes()))
        orphan_path.unlink()
        with sqlite3.connect(self.home/'state_5.sqlite') as db:
            db.execute('DELETE FROM threads WHERE id=?',(orphan,))
        rows={row['id']:row for row in self.run_action('list')['result']['sessions']}
        self.assertEqual(rows[child]['parentThreadId'],root)
        self.assertIn(orphan,self.run_action('existingIds')['result'])
        self.assertEqual(self.calls(),[])

    def test_compressed_sibling_cannot_follow_a_symlink(self):
        sid,path=self.add()
        content=path.read_bytes(); path.unlink()
        outside=self.home/'outside.jsonl'; outside.write_bytes(content)
        path.with_suffix('.jsonl.zst').symlink_to(outside)
        result=self.run_action('list')
        self.assertFalse(result['ok'],result)
        self.assertIn('Symlinked session file',result['error'])
        self.assertEqual(outside.read_bytes(),content)
        self.assertEqual(self.calls(),[])

    def test_absent_index_returns_empty_without_app_server(self):
        (self.home/'state_5.sqlite').unlink()
        result=self.run_action('list')
        self.assertEqual(result,{'ok':True,'result':{'sessions':[],'total':0}})
        self.assertEqual(self.calls(),[])

    def test_existing_ids_includes_orphan_subagents_omitted_from_grouped_list(self):
        orphan,_=self.add(source={'subAgent':{'other':'orphan'}})
        self.assertEqual(self.run_action('list')['result']['sessions'],[])
        self.assertIn(orphan,self.run_action('existingIds')['result'])

    def test_highest_numeric_index_and_older_schema_without_name(self):
        self.add(title='Lower version')
        sid,path=self.add(title='  Index title  ')
        with sqlite3.connect(self.home/'state_12.sqlite') as db:
            db.execute('CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, cwd TEXT, updated_at INTEGER, source TEXT, archived INTEGER)')
            db.execute('INSERT INTO threads VALUES (?,?,?,?,?,?,?)',(sid,str(path),'  Index title  ','/higher',200,'"exec"',0))
        result=self.run_action('list')
        self.assertTrue(result['ok'],result)
        self.assertEqual([(row['id'],row['title'],row['sessionKind']) for row in result['result']['sessions']],[(sid,'Index title','external')])
        self.assertEqual(self.calls(),[])

    def test_falls_back_to_latest_index_in_sqlite_only_when_root_has_no_index(self):
        sid,path=self.add(title='Nested index')
        sqlite_dir=self.home/'sqlite'
        sqlite_dir.mkdir()
        root_index=self.home/'state_5.sqlite'
        nested_index=sqlite_dir/'state_12.sqlite'
        root_index.rename(nested_index)
        with sqlite3.connect(nested_index) as db:
            db.execute('UPDATE threads SET rollout_path=? WHERE id=?',(path.relative_to(self.home).as_posix(),sid))
        with sqlite3.connect(sqlite_dir/'state_9.sqlite') as db:
            db.execute('CREATE TABLE threads(id TEXT PRIMARY KEY)')
        before=nested_index.read_bytes()

        result=self.run_action('list')
        self.assertTrue(result['ok'],result)
        self.assertEqual([(row['id'],row['title']) for row in result['result']['sessions']],[(sid,'Nested index')])
        self.assertEqual(result['result']['sessions'][0]['sizeBytes'],path.stat().st_size)
        self.assertEqual(nested_index.read_bytes(),before)

        root_index.write_bytes(before)
        with sqlite3.connect(root_index) as db:
            db.execute('DELETE FROM threads')
        self.assertEqual(self.run_action('list')['result']['sessions'],[])
        root_index.write_bytes(b'not a database')
        result=self.run_action('list')
        self.assertFalse(result['ok'],result)
        self.assertIn('Cannot read Codex session index state_5.sqlite',result['error'])
        self.assertEqual(self.calls(),[])

    def test_skips_symlinked_index_and_sqlite_directory(self):
        sid,_=self.add()
        root_index=self.home/'state_5.sqlite'
        sqlite_dir=self.home/'sqlite'
        with tempfile.TemporaryDirectory() as outside:
            outside_index=Path(outside)/root_index.name
            outside_index.write_bytes(root_index.read_bytes())
            root_index.unlink()
            root_index.symlink_to(outside_index)
            sqlite_dir.symlink_to(outside,target_is_directory=True)
            self.assertEqual(self.run_action('list')['result']['sessions'],[])

            sqlite_dir.unlink()
            sqlite_dir.mkdir()
            (sqlite_dir/'state_12.sqlite').symlink_to(outside_index)
            with sqlite3.connect(sqlite_dir/'state_9.sqlite') as db:
                db.execute('CREATE TABLE threads(id TEXT PRIMARY KEY)')
            result=self.run_action('list')
            self.assertFalse(result['ok'],result)
            self.assertIn('incompatible threads schema',result['error'])
        self.assertEqual(self.calls(),[])

    def test_corrupt_or_incompatible_index_reports_error_without_fallback(self):
        sid,_=self.add()
        newer=self.home/'state_12.sqlite'
        newer.write_bytes(b'not a database')
        corrupt=self.run_action('list')
        self.assertFalse(corrupt['ok'])
        self.assertIn('Cannot read Codex session index',corrupt['error'])
        newer.unlink()
        with sqlite3.connect(newer) as db: db.execute('CREATE TABLE threads(id TEXT PRIMARY KEY)')
        incompatible=self.run_action('list')
        self.assertFalse(incompatible['ok'])
        self.assertIn('incompatible threads schema',incompatible['error'])
        self.assertEqual(self.calls(),[])
        with sqlite3.connect(self.home/'state_5.sqlite') as db:
            self.assertEqual(db.execute('SELECT id FROM threads').fetchone()[0],sid)

if __name__=='__main__': unittest.main()
