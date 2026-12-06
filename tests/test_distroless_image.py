"""Smoke-test the shell-free image without signing into Google.

Usage: python3 tests/test_distroless_image.py IMAGE RUNTIME_DEPS_IMAGE
"""
import http.client
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid


def docker(*args, **kwargs):
    return subprocess.run(['docker', *args], check=True, capture_output=True,
                          text=True, **kwargs).stdout.strip()


def wait_for_api(container):
    port = int(docker('port', container, '8080/tcp').rsplit(':', 1)[1])
    for _ in range(150):
        try:
            conn = http.client.HTTPConnection('127.0.0.1', port, timeout=1)
            conn.request('GET', '/v1/models')
            response = conn.getresponse()
            assert response.status == 401, response.status
            response.read()
            conn.close()
            return
        except OSError:
            if docker('inspect', '-f', '{{.State.Running}}', container) != 'true':
                raise AssertionError(docker('logs', container))
            time.sleep(.2)
    raise AssertionError('Proxy did not start: ' + docker('logs', container))


image, dependencies = sys.argv[1:]
volume = 'agyproxy-distroless-test-' + uuid.uuid4().hex
containers = []
docker('volume', 'create', volume)
try:
    helper = docker('create', '--entrypoint', '/usr/bin/secret-tool', dependencies)
    containers.append(helper)
    with tempfile.TemporaryDirectory(prefix='agyproxy-distroless-') as directory:
        secret_tool = str(Path(directory) / 'secret-tool')
        docker('cp', helper + ':/usr/bin/secret-tool', secret_tool)
        for replacement in range(2):
            container = docker('run', '-d', '-p', '127.0.0.1::8080',
                               '-e', 'AGYPROXY_API_KEY=fixture-key',
                               '-v', volume + ':/data', image)
            containers.append(container)
            wait_for_api(container)

            if replacement == 0:
                export = subprocess.Popen(['docker', 'export', container], stdout=subprocess.PIPE)
                with tarfile.open(fileobj=export.stdout, mode='r|') as archive:
                    files = {member.name.lstrip('./') for member in archive}
                assert export.wait() == 0
                forbidden = {'bin/sh', 'usr/bin/sh', 'bin/bash', 'usr/bin/bash',
                             'usr/bin/apt', 'usr/bin/apt-get', 'usr/bin/curl',
                             'usr/bin/wget', 'bin/busybox'}
                assert not files.intersection(forbidden), files.intersection(forbidden)
                print('No shell, package manager, or downloader in runtime image.')
                doctor = subprocess.run(['docker', 'exec', container,
                    '/usr/local/bin/docker-entrypoint', 'agyproxy', 'doctor'],
                    capture_output=True, text=True)
                assert doctor.returncode == 1 and 'Authentication required' in doctor.stdout + doctor.stderr, doctor.stdout + doctor.stderr

            version = docker('exec', container, '/usr/local/bin/docker-entrypoint', 'agy', '--version')
            assert '1.5.25' in version, version
            docker('cp', secret_tool, container + ':/tmp/secret-tool')
            command = ['exec', '-i', container, '/usr/local/bin/docker-entrypoint', '/tmp/secret-tool']
            if replacement == 0:
                docker(*command, 'store', '--label=distroless-test', 'service',
                       'agyproxy-distroless-test', input='fixture-secret\n')
            secret = docker(*command, 'lookup', 'service', 'agyproxy-distroless-test')
            assert secret == 'fixture-secret', 'Keyring secret did not persist'
            if replacement == 0:
                docker('restart', '-t', '10', container)
                wait_for_api(container)
                assert docker(*command, 'lookup', 'service', 'agyproxy-distroless-test') == 'fixture-secret'
                print('Container restart recovers the D-Bus session and keyring.')
            docker('stop', '-t', '10', container)
            assert docker('inspect', '-f', '{{.State.ExitCode}}', container) == '0'
            assert 'agyproxy shut down cleanly' in docker('logs', container)
            print('CLI and keyring work; proxy handles SIGTERM cleanly.')
        print('Stored keyring credentials survive container replacement.')
finally:
    for container in reversed(containers):
        subprocess.run(['docker', 'rm', '-f', container], capture_output=True, check=False)
    subprocess.run(['docker', 'volume', 'rm', volume], capture_output=True, check=False)
