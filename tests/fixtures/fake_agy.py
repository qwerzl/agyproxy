"""Deterministic CLI/ACP fixture. It never calls a model provider."""
import json
from pathlib import Path
import sys

root = Path(__file__).parent
config = json.loads((root / 'config.json').read_text())

def emit(message):
    print(json.dumps(message), flush=True)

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
    method = request['method']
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
        result = {'sessionId': f'test-{next_session}', 'models': {
            'currentModelId': 'gemini-test',
            'availableModels': [{'modelId': model, 'name': model} for model in config.get('models', ['gemini-test', 'claude-test'])]
        }}
    elif method == 'session/prompt':
        session_id = request['params']['sessionId']
        with (root / 'prompts').open('a') as log:
            log.write('prompt\n')
        behavior = config.get('behavior', 'ok')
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
