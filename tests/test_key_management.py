"""Exercise key management over HTTP with a local fake ACP, never Google."""
import http.client
from html import unescape
from html.parser import HTMLParser
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from urllib.parse import urlencode

BINARY = Path(sys.argv.pop(1)).resolve()
ADMIN = {'Authorization': 'Bearer bootstrap-test-key'}


class Inputs(HTMLParser):
    def __init__(self, html):
        super().__init__()
        self.values = {}
        self.feed(html)

    def handle_starttag(self, tag, attributes):
        attrs = dict(attributes)
        if tag == 'input':
            self.values[attrs.get('id') or attrs.get('name')] = attrs.get('value')


class KeyManagement(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='agyproxy-keys-http-')
        self.root = Path(self.temp.name)
        fake = self.root / 'agy'
        fake.write_text('#!' + sys.executable + '\n' +
                        (Path(__file__).parent / 'fixtures/fake_agy.py').read_text())
        fake.chmod(0o700)
        (self.root / 'config.json').write_text(json.dumps({'quota': [[1, 1], [1, 1]]}))
        self.log = (self.root / 'server.log').open('w')
        self.command = [str(BINARY), '--api-key', 'bootstrap-test-key',
                        '--api-keys-file', str(self.root / 'keys.json'),
                        '--agy-bin', str(fake), '--runtime-dir', str(self.root / 'workspace')]
        self.start()

    def start(self):
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            self.port = sock.getsockname()[1]
        self.process = subprocess.Popen(self.command + ['--bind', f'127.0.0.1:{self.port}'],
                                        stdout=self.log, stderr=self.log)
        for _ in range(100):
            try:
                self.request('GET', '/ui/keys')
                return
            except OSError:
                if self.process.poll() is not None:
                    self.fail((self.root / 'server.log').read_text())
                time.sleep(.05)
        self.fail('Server did not become ready')

    def stop(self):
        self.process.terminate()
        self.process.wait(timeout=5)

    def tearDown(self):
        self.stop()
        self.log.close()
        self.temp.cleanup()

    def request(self, method, path, headers=None, form=None):
        conn = http.client.HTTPConnection('127.0.0.1', self.port, timeout=10)
        headers = dict(headers or {})
        body = None
        if form is not None:
            body = urlencode(form)
            headers['Content-Type'] = 'application/x-www-form-urlencoded'
        try:
            conn.request(method, path, body, headers)
            response = conn.getresponse()
            return response.status, dict(response.getheaders()), response.read().decode()
        finally:
            conn.close()

    def csrf(self):
        status, _, body = self.request('GET', '/ui/keys', ADMIN)
        self.assertEqual(status, 200)
        return Inputs(body).values['csrf_token']

    def create(self, name='My editor'):
        status, headers, body = self.request('POST', '/ui/keys', ADMIN,
                                            {'name': name, 'csrf_token': self.csrf()})
        self.assertEqual(status, 200, body)
        self.assertEqual(headers['cache-control'], 'no-store')
        return Inputs(body).values['new-api-key']

    def test_create_restart_and_revoke(self):
        token = self.create('<img src=x onerror=alert(1)>')
        self.assertTrue(token.startswith('sk-agy-'))
        for headers in [{'Authorization': 'Bearer ' + token}, {'X-API-Key': token}, ADMIN]:
            self.assertEqual(self.request('GET', '/v1/models', headers)[0], 200)
        store = (self.root / 'keys.json').read_text()
        self.assertNotIn(token, store)
        stale_csrf = self.csrf()
        self.stop()
        self.start()
        self.assertEqual(self.request('GET', '/v1/models', {'X-API-Key': token})[0], 200)
        status, headers, body = self.request('GET', '/ui/keys', ADMIN)
        self.assertEqual(status, 200)
        self.assertNotIn(token, body)
        self.assertNotIn('<img src=x', body)
        self.assertIn('<img src=x onerror=alert(1)>', unescape(body))
        key_id = json.loads(store)[0]['id']
        route = f'/ui/keys/{key_id}/revoke'
        self.assertEqual(self.request('POST', route, ADMIN, {'csrf_token': stale_csrf})[0], 403)
        self.assertEqual(self.request('POST', route, ADMIN, {'csrf_token': self.csrf()})[0], 303)
        self.assertEqual(self.request('GET', '/v1/models', {'X-API-Key': token})[0], 401)
        self.assertEqual(self.request('GET', '/v1/models', ADMIN)[0], 200)
        self.stop()
        self.start()
        self.assertEqual(self.request('GET', '/v1/models', {'X-API-Key': token})[0], 401)

    def test_client_keys_cannot_manage_keys_and_cookies_cannot_authorize_api(self):
        token = self.create()
        client = {'Authorization': 'Bearer ' + token}
        csrf = self.csrf()
        self.assertEqual(self.request('GET', '/ui/keys')[0], 303)
        self.assertEqual(self.request('GET', '/ui/keys', client)[0], 303)
        for headers in [{}, client, {'Cookie': 'agyproxy_key=' + token}]:
            self.assertEqual(self.request('POST', '/ui/keys', headers,
                                         {'name': 'Unauthorized', 'csrf_token': csrf})[0], 401)
        cookie = {'Cookie': 'agyproxy_key=bootstrap-test-key'}
        self.assertEqual(self.request('GET', '/ui/keys', cookie)[0], 200)
        self.assertEqual(self.request('GET', '/v1/models', cookie)[0], 401)
        self.assertEqual(self.request('POST', '/ui/keys', ADMIN,
                                     {'name': 'Bad CSRF', 'csrf_token': 'wrong'})[0], 403)
        self.assertEqual(self.request('POST', '/ui/keys', ADMIN,
                                     {'name': ' ', 'csrf_token': csrf})[0], 400)
        self.assertEqual(len(json.loads((self.root / 'keys.json').read_text())), 1)

    def test_empty_managed_store_does_not_allow_anonymous_api_access(self):
        self.assertEqual(self.request('GET', '/v1/models')[0], 401)
        self.assertEqual(self.request('GET', '/v1/models', {'X-API-Key': 'invalid'})[0], 401)


if __name__ == '__main__':
    unittest.main()
