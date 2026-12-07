"""Verify tool-call continuation all the way from HTTP to ACP, without Google."""
import os
import http.client
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

try:
    from openai import OpenAI
except ImportError:
    OpenAI = None

binary = str(Path(sys.argv[1]).resolve())
with tempfile.TemporaryDirectory(prefix='agyproxy-history-test-') as directory:
    root = Path(directory)
    fake = root / 'agy'
    fake.write_text('#!' + sys.executable + '\n' + (Path(__file__).parent / 'fixtures/fake_agy.py').read_text())
    fake.chmod(0o700)
    (root / 'config.json').write_text(json.dumps({'quota': [[1, 1], [1, 1]], 'capture': True, 'behavior': 'native'}))
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    with (root / 'server.log').open('w') as log:
        process = subprocess.Popen([binary, '--bind', f'127.0.0.1:{port}', '--agy-bin', str(fake), '--runtime-dir', str(root / 'workspace')], stdout=log, stderr=log, env={**os.environ, "HOME":str(root)})
        try:
            def request(endpoint, body, api_key=None):
                conn = http.client.HTTPConnection('127.0.0.1', port, timeout=10)
                headers = {'Content-Type': 'application/json'}
                if api_key: headers['Authorization'] = 'Bearer ' + api_key
                conn.request('POST', endpoint, json.dumps(body), headers)
                response = conn.getresponse()
                status, data = response.status, response.read().decode()
                conn.close()
                return status, data
            for _ in range(100):
                try:
                    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=1)
                    conn.request('GET', '/health')
                    conn.getresponse().read()
                    conn.close()
                    break
                except OSError:
                    time.sleep(.05)
            for stream in (False, True):
                messages = [{'role': 'user', 'content': 'Read fixture.md and finish the task.'}]
                body = {'model': 'gemini-test', 'messages': messages, 'stream': stream,
                        'tools': [{'type': 'function', 'function': {'name': 'read_note', 'parameters': {'type': 'object', 'properties': {'path': {'type': 'string'}}}}}]}
                status, data = request('/v1/chat/completions', body)
                assert status == 200, data
                if stream:
                    chunks = [json.loads(line[6:]) for line in data.splitlines() if line.startswith('data: ') and line != 'data: [DONE]']
                    calls = [call for chunk in chunks for choice in chunk['choices'] for call in choice['delta'].get('tool_calls', [])]
                    call = {key: value for key, value in calls[0].items() if key != 'index'}
                    assert chunks[-1]['choices'][0]['finish_reason'] == 'tool_calls'
                else:
                    result = json.loads(data)
                    call = result['choices'][0]['message']['tool_calls'][0]
                    assert result['choices'][0]['finish_reason'] == 'tool_calls'
                output = 'BEGIN_TOOL_RESULT_SENTINEL\n' + 'large fixture content\n' * 10000 + 'END_TOOL_RESULT_SENTINEL'
                messages += [{'role': 'assistant', 'content': None, 'tool_calls': [call]},
                             {'role': 'tool', 'tool_call_id': call['id'], 'content': output}]
                status, continued = request('/v1/chat/completions', body)
                assert status == 200, continued
                assert 'History received; task complete.' in continued, continued
                captured = [json.loads(line) for line in (root / 'captured.jsonl').read_text().splitlines()]
                prompt = [entry for entry in captured if entry['method'] == 'session/prompt'][-1]
                assert len(prompt['params']['prompt']) == 1
                assert prompt['params']['prompt'][0]['text'] == messages[0]['content']
                results = [json.loads(line) for line in (root / 'native-results.jsonl').read_text().splitlines()]
                import hashlib
                assert results[-1]['sha256'] == hashlib.sha256(output.encode()).hexdigest()
                assert results[-1]['session'] == prompt['params']['sessionId']
                messages.append({'role':'assistant','content':'History received; task complete.'})
                messages.append({'role':'user','content':'Continue without reading again.'})
                status, followed = request('/v1/chat/completions', body)
                assert status == 200 and 'Native follow-up received.' in followed, followed
            for stream in (False, True):
                inputs = [{'role': 'user', 'content': 'PARALLEL_TOOL_TEST: read both notes.'}]
                body = {'model': 'gemini-test', 'input': inputs, 'stream': stream,
                        'tools': [{'type': 'function', 'name': name, 'parameters': {'type': 'object', 'properties': {'path': {'type': 'string'}}}}
                                  for name in ('read_note', 'read_other')]}
                status, data = request('/v1/responses', body)
                assert status == 200, data
                def events(data):
                    return [json.loads(line[6:]) for line in data.splitlines() if line.startswith('data: ')]
                if stream:
                    stream_events = events(data)
                    assert [event['sequence_number'] for event in stream_events] == list(range(len(stream_events)))
                    assert sum(event['type'] == 'response.function_call_arguments.delta' for event in stream_events) == 2
                    assert sum(event['type'] == 'response.function_call_arguments.done' for event in stream_events) == 2
                    response = stream_events[-1]['response']
                    assert stream_events[-1]['type'] == 'response.completed'
                else:
                    response = json.loads(data)
                assert response['usage']['input_tokens'] == 200 and response['usage']['input_tokens_details']['cached_tokens'] == 80
                assert response['usage']['output_tokens'] == 15 and response['usage']['total_tokens'] == 215
                assert response['usage']['output_tokens_details']['reasoning_tokens'] == 9
                calls = [item for item in response['output'] if item['type'] == 'function_call']
                assert [call['name'] for call in calls] == ['read_note', 'read_other'], response
                assert len({call['call_id'] for call in calls}) == 2
                inputs.extend(response['output'])
                for index, call in enumerate(calls):
                    inputs.append({'type': 'function_call_output', 'call_id': call['call_id'],
                                   'output': f'TOOL_RESULT_SENTINEL_{index}\n' + 'file content\n' * 10000})
                if not stream:
                    # A fresh key has no native session. It can recover exactly the data
                    # it supplies, including parallel results and a trailing user turn.
                    independent = [*inputs, {'role':'user','content':'continue'}]
                    independent[-2] = {**independent[-2], 'output':'other-key fixture ' * 500 + 'independent-only-end'}
                    status, fresh = request('/v1/responses', {**body,'input':independent}, api_key='another-client')
                    assert status == 200 and 'Recovered 2 completed results: independent-only-end' in fresh, fresh
                    for mutated in (inputs[:-1], inputs + [inputs[-1]], inputs[:-1] + [{'role':'user','content':'still missing an output'}]):
                        status, denied = request('/v1/responses', {**body,'input':mutated})
                        assert status == 400, denied
                # Capy supplies user context alongside the two pending tool results.
                inputs.insert(-1, {'role':'user','content':'extra context ' * 800 + 'CAPY_UPDATE_END'})
                status, data = request('/v1/responses', body)
                assert status == 200, data
                response = events(data)[-1]['response'] if stream else json.loads(data)
                assert response['usage']['input_tokens'] == 50 and response['usage']['input_tokens_details']['cached_tokens'] == 20
                assert response['usage']['output_tokens'] == 10 and response['usage']['total_tokens'] == 60
                assert response['usage']['output_tokens_details']['reasoning_tokens'] == 3
                assert response['output_text'] == 'History received; task complete.CAPY_UPDATE_END', response
                assert all(item['type'] != 'function_call' for item in response['output'])
                captured = [json.loads(line) for line in (root / 'captured.jsonl').read_text().splitlines()]
                prompt = [entry for entry in captured if entry['method'] == 'session/prompt' and 'PARALLEL_TOOL_TEST' in str(entry['params']['prompt'])][-1]
                assert 'PARALLEL_TOOL_TEST' in json.dumps(prompt['params']['prompt'])
                assert 'TOOL_RESULT_SENTINEL' not in json.dumps(prompt['params']['prompt'])
                results = [json.loads(line) for line in (root / 'native-results.jsonl').read_text().splitlines()]
                assert {result['id'] for result in results[-2:]} == {call['call_id'] for call in calls}
                assert results[-1]['session'] == results[-2]['session'] == prompt['params']['sessionId']
                for index, result in enumerate(results[-2:]):
                    assert result['sha256'] == hashlib.sha256((f'TOOL_RESULT_SENTINEL_{index}\n' + 'file content\n' * 10000).encode()).hexdigest()
            if OpenAI is not None:
                from openai import DefaultHttpxClient
                with OpenAI(base_url=f'http://127.0.0.1:{port}/v1', api_key='fixture', max_retries=0,
                            http_client=DefaultHttpxClient(trust_env=False)) as client:
                    tools = [{'type': 'function', 'name': 'read_note', 'parameters': {'type': 'object', 'properties': {}}}]
                    for stream in (False, True):
                        inputs = [{'role': 'user', 'content': 'Read the note.'}]
                        if stream:
                            with client.responses.stream(model='gemini-test', input=inputs, tools=tools) as events_stream:
                                list(events_stream)
                                response = events_stream.get_final_response()
                        else:
                            response = client.responses.create(model='gemini-test', input=inputs, tools=tools,
                                tool_choice={'type':'function','name':'read_note'})
                        call = next(item for item in response.output if item.type == 'function_call')
                        inputs += [item.model_dump(exclude_unset=True) for item in response.output]
                        inputs.append({'type': 'function_call_output', 'call_id': call.call_id, 'output': 'TOOL_RESULT_SENTINEL'})
                        if stream:
                            with client.responses.stream(model='gemini-test', input=inputs, tools=tools) as events_stream:
                                list(events_stream)
                                response = events_stream.get_final_response()
                        else:
                            response = client.responses.create(model='gemini-test', input=inputs, tools=tools)
                        assert response.output_text == 'History received; task complete.'
                print('Official OpenAI SDK create() and stream() tool continuations passed.')
            for unsupported in [
                {'input': 'continue', 'previous_response_id': 'resp_one'},
                {'input': 'search', 'tools': [{'type': 'web_search'}]},
                {'input': [{'type': 'item_reference', 'id': 'item_one'}]},
            ]:
                status, error = request('/v1/responses', {'model': 'gemini-test', **unsupported})
                assert status == 400, error
            conn = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
            conn.request('POST', '/v1/responses', json.dumps({'model': 'gemini-test', 'stream': True, 'input': 'DISCONNECT_TEST', 'tools':[{'type':'function','name':'read_note','parameters':{'type':'object'}}]}), {'Content-Type': 'application/json'})
            response = conn.getresponse()
            assert response.status == 200
            response.read(1)
            response.close()
            conn.close()
            for _ in range(200):
                if (root / 'cancelled').exists():
                    break
                time.sleep(.01)
            else:
                raise AssertionError('Responses disconnect did not cancel the ACP session')
            assert 'TOOL_RESULT_SENTINEL' not in (root / 'server.log').read_text()
            print('Native MCP continuations preserve parallel results byte-for-byte and retain the ACP session.')
            print('Chat and Responses streaming, tool IDs, follow-up turns and host-tool denial passed.')
            print('Unsupported stored references rejected explicitly; no prompt content in logs.')
        finally:
            process.terminate()
            process.wait(timeout=5)
