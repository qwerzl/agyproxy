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

for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    if method == 'session/cancel':
        (root / 'cancelled').touch()
    if 'id' not in request:
        continue
    result = {}
    if method == 'initialize':
        result = {'agentInfo': {'version': 'test'}}
    elif method == 'session/new':
        result = {'sessionId': 'test', 'models': {
            'currentModelId': 'gemini-test',
            'availableModels': [{'modelId': model, 'name': model} for model in config.get('models', ['gemini-test', 'claude-test'])]
        }}
    elif method == 'session/prompt':
        with (root / 'prompts').open('a') as log:
            log.write('prompt\n')
        behavior = config.get('behavior', 'ok')
        if behavior in ('disabled', 'prefix'):
            chunks = ['\n', '⚠ This ser', 'vice has been disabled in this account for violation of Terms of Service.'] if behavior == 'disabled' else ['Th', 'is']
            for chunk in chunks:
                emit({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
                    'sessionId': 'test', 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': chunk}}
                }})
        if behavior == 'disabled_rpc':
            emit({'jsonrpc': '2.0', 'id': request['id'], 'error': {'code': -32000, 'message': 'TOS_VIOLATION: account disabled'}})
            continue
        if behavior in ('ok', 'partial', 'hang'):
            emit({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
                'sessionId': 'test', 'update': {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': root.name}}
            }})
        if behavior == 'hang':
            continue
        if behavior in ('quota', 'partial'):
            emit({'jsonrpc': '2.0', 'id': request['id'], 'error': {'code': -32000, 'message': 'RESOURCE_EXHAUSTED: weekly quota exhausted'}})
            continue
        result = {'stopReason': 'end_turn'}
    emit({'jsonrpc': '2.0', 'id': request['id'], 'result': result})
