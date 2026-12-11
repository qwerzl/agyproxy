"""Deterministic CLI/ACP fixture. It never calls a model provider."""
import json
from pathlib import Path
import sys
import threading
import urllib.request
import hashlib
import queue
import sqlite3
import re

root = Path(__file__).parent
config = json.loads((root / 'config.json').read_text())

write_lock = threading.Lock()
def emit(message):
    with write_lock:
        print(json.dumps(message), flush=True)

sessions = {}
permissions = {}
def native_prompt(request):
    sid = request['params']['sessionId']
    session = sessions[sid]
    prompt = json.dumps(request['params']['prompt'])
    def text(value):
        emit({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':sid,'update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':value}}}})
    def mcp(method, params):
        spec = session['mcp']
        headers = {h['name']: h['value'] for h in spec['headers']}
        headers['Content-Type'] = 'application/json'
        req = urllib.request.Request(spec['url'], json.dumps({'jsonrpc':'2.0','id':1,'method':method,'params':params}).encode(), headers)
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=20) as response:
            data = json.load(response)
        assert 'error' not in data, data
        return data['result']
    def read_value(record):
        if 'output' in record:
            return record['output']
        data = ''
        offset = 0
        while offset is not None:
            response = mcp('tools/call', {'name':'read_result','arguments':{'call_id':record['call_id'],'offset':offset}})
            page = json.loads(response['content'][0]['text'])
            data += page['output']
            offset = page['next_offset']
        return data
    try:
        if 'DISCONNECT_TEST' in prompt:
            text('waiting')
            return
        if 'Resume the supplied conversation.' in prompt:
            ref = re.search(r'with call_id (history-\w+)', prompt).group(1)
            history = json.loads(read_value({'call_id':ref}))
            detail = [read_value(row['data']) for row in history if row['role'] == 'function_call_output']
            text('Recovered ' + str(len(detail)) + ' completed results: ' + detail[-1][-20:])
            session['finished'] = True
        elif session.get('finished'):
            text('Native follow-up received.')
        else:
            assert session['mcp'], 'Native tools missing from session/new'
            tools = mcp('tools/list', {})['tools']
            assert [t['name'] for t in tools] == ['call_tools','read_result']
            for target, name, expected in [(sid,'run_command','cancelled'),('foreign-session','mcp_client_call_tools','cancelled'),(sid,'mcp_client_call_tools','selected')]:
                permission_id = sid + target + name
                wait = permissions[permission_id] = queue.Queue()
                emit({'jsonrpc':'2.0','id':permission_id,'method':'session/request_permission','params':{'sessionId':target,'toolCall':{'name':name},'options':[{'kind':'allow_once','optionId':'allow'}]}})
                answer = wait.get(timeout=5)
                assert answer['result']['outcome']['outcome'] == expected, answer
            for target, server, tool, expected in [
                (sid,'client','call_tools','selected'),
                (sid,'client','read_result','selected'),
                (sid,'other','call_tools','cancelled'),
                (sid,'client','run_command','cancelled'),
                ('foreign-session','client','call_tools','cancelled'),
            ]:
                permission_id = sid + target + server + tool
                wait = permissions[permission_id] = queue.Queue()
                emit({'jsonrpc':'2.0','id':permission_id,'method':'session/request_permission','params':{
                    'sessionId':target,'toolCall':{'name':'call_mcp_tool','args':{'ServerName':server,'ToolName':tool}},
                    'options':[{'kind':'allow_once','optionId':'allow'}]}})
                answer = wait.get(timeout=5)
                assert answer['result']['outcome']['outcome'] == expected, answer
            names = ['read_note','read_other'] if 'PARALLEL_TOOL_TEST' in prompt else ['read_note']
            dbdir = Path.home()/'.gemini/antigravity-cli/conversations'
            dbdir.mkdir(parents=True, exist_ok=True)
            # ModelUsage {input:120, output:15, cached:80, thinking:9, visible:6}.
            usage = bytes.fromhex('1078180f285048095006')
            model = bytes([0x22,len(usage)]) + usage
            with sqlite3.connect(dbdir/(sid+'.db')) as db:
                db.execute('CREATE TABLE IF NOT EXISTS gen_metadata(idx INTEGER PRIMARY KEY, data BLOB)')
                db.execute('INSERT INTO gen_metadata VALUES(0,?)',(bytes([0x0a,len(model)])+model,))
                if 'PARALLEL_TOOL_TEST' in prompt:
                    # An internal generation preceding the client-visible call.
                    prior = bytes.fromhex('0a0c220a10071802280548015001')
                    db.execute('UPDATE gen_metadata SET idx = 1 WHERE idx = 0')
                    db.execute('INSERT INTO gen_metadata VALUES(0,?)',(prior,))
            result = mcp('tools/call', {'name':'call_tools','arguments':{'calls':[{'name':name,'arguments':{'path':name+'.md'}} for name in names]}})
            batch = json.loads(result['content'][0]['text'])
            outputs = batch['results']
            for output in outputs:
                text_output = read_value(output)
                if 'first_text' in output:
                    assert text_output.startswith(output['first_text']) and text_output.endswith(output['last_text'])
                    # Jump to a known passage at the end without walking its preceding pages.
                    needle = text_output[-18:]
                    r = mcp('tools/call', {'name':'read_result','arguments':{
                        'call_id':output['call_id'], 'query':needle, 'offset':len(text_output.encode())-18}})
                    page = json.loads(r['content'][0]['text'])
                    assert page['found'] and needle in page['output']
                    r = mcp('tools/call', {'name':'read_result','arguments':{
                        'call_id':output['call_id'], 'query':needle, 'offset':page['next_search_offset']}})
                    assert json.loads(r['content'][0]['text'])['found'] is False
                with (root/'native-results.jsonl').open('a') as log:
                    log.write(json.dumps({'session':sid,'id':output['call_id'],'bytes':len(text_output.encode()),'sha256':hashlib.sha256(text_output.encode()).hexdigest()})+'\n')
            updates = [json.loads(read_value(item))[0]['text'] for item in batch['user_messages']]
            text('History received; task complete.' + ''.join(update[-15:] for update in updates))
            session['finished'] = True
        extra = 'PARALLEL_TOOL_TEST' in prompt
        emit({'jsonrpc':'2.0','id':request['id'],'result':{'stopReason':'end_turn','usage':{
            'inputTokens':150+7*extra,'cachedReadTokens':100+5*extra,'outputTokens':25+2*extra,
            'thoughtTokens':12+extra,'totalTokens':275+14*extra}}})
    except Exception as error:
        emit({'jsonrpc':'2.0','id':request['id'],'error':{'code':-32603,'message':str(error)}})

if '-p' in sys.argv:
    if '/credits' in sys.argv:
        data = {'remaining_credits': 0}
    else:
        data = {'groups': [
            {'name': name, 'buckets': [
                {'id': window, 'name': window, 'window': window, 'remaining_fraction': fraction}
                for window, fraction in zip(('5h', 'weekly'), fractions)
            ]}
            for name, fractions in zip(('Gemini Models', 'Claude and GPT models'), config['quota'])
        ]}
    emit({'status': 'SUCCESS', 'command': {'data': data}})
    sys.exit()

next_session = 0
for line in sys.stdin:
    request = json.loads(line)
    method = request.get('method', '')
    if not method and request.get('id') in permissions:
        permissions.pop(request['id']).put(request)
        continue
    if config.get('capture') and method in ('session/new', 'session/prompt'):
        with (root / 'captured.jsonl').open('a') as log:
            log.write(json.dumps(request) + '\n')
    if method == 'session/cancel':
        (root / 'cancelled').touch()
    if 'id' not in request:
        continue
    result = {}
    if method == 'initialize':
        result = {'agentInfo': {'version': 'test'}}
    elif method == 'session/new':
        next_session += 1
        sessions[f'test-{next_session}'] = {'mcp':next(iter(request['params'].get('mcpServers',[])),None)}
        result = {'sessionId': f'test-{next_session}', 'models': {
            'currentModelId': 'gemini-test',
            'availableModels': [{'modelId': model, 'name': model} for model in config.get('models', ['gemini-test', 'claude-test'])]
        }}
    elif method == 'session/prompt':
        session_id = request['params']['sessionId']
        with (root / 'prompts').open('a') as log:
            log.write('prompt\n')
        behavior = config.get('behavior', 'ok')
        if behavior == 'native':
            threading.Thread(target=native_prompt,args=(request,),daemon=True).start()
            continue
        if behavior == 'conversation' and 'DISCONNECT_TEST' in json.dumps(request['params']['prompt']):
            behavior = 'hang'
        if behavior == 'conversation':
            prompt = json.dumps(request['params']['prompt'])
            reply = 'History received; task complete.' if 'TOOL_RESULT_SENTINEL' in prompt else '<tool_call>{"name":"read_note","arguments":{"path":"fixture.md"}}</tool_call>'
            if 'PARALLEL_TOOL_TEST' in prompt and 'TOOL_RESULT_SENTINEL' not in prompt:
                reply += '<tool_call>{"name":"read_other","arguments":{"path":"other.md"}}</tool_call>'
            emit({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
                'sessionId': session_id, 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': reply}}
            }})
        if behavior in ('disabled', 'prefix'):
            chunks = ['\n', '⚠ This ser', 'vice has been disabled in this account for violation of Terms of Service.'] if behavior == 'disabled' else ['Th', 'is']
            for chunk in chunks:
                emit({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
                    'sessionId': session_id, 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': chunk}}
                }})
        if behavior == 'disabled_rpc':
            emit({'jsonrpc': '2.0', 'id': request['id'], 'error': {'code': -32000, 'message': 'TOS_VIOLATION: account disabled'}})
            continue
        if behavior in ('ok', 'partial', 'hang'):
            emit({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
                'sessionId': session_id, 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': root.name}}
            }})
        if behavior == 'hang':
            continue
        if behavior in ('quota', 'partial'):
            emit({'jsonrpc': '2.0', 'id': request['id'], 'error': {'code': -32000, 'message': 'RESOURCE_EXHAUSTED: weekly quota exhausted'}})
            continue
        result = {'stopReason': 'end_turn'}
    emit({'jsonrpc': '2.0', 'id': request['id'], 'result': result})
