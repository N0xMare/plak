"""Bring up a disposable native stack without inheriting any Plak configuration."""

import argparse
from contextlib import ExitStack, suppress
import hashlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid


class FakeChat(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        if self.path != '/v1/chat/completions':
            self.send_error(404)
            return
        self.rfile.read(int(self.headers.get('Content-Length', '0')))
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        for delta, finish in [
            ({'role': 'assistant', 'content': 'Hello from dev-host!'}, None),
            ({}, 'stop'),
        ]:
            choice = {'index': 0, 'delta': delta, 'finish_reason': finish}
            self.wfile.write(f'data: {json.dumps({"choices": [choice]})}\n\n'.encode())
        self.wfile.write(b'data: [DONE]\n\n')


def settings(base_url):
    return {
        'revision': 1,
        'default_profile': {'root': 'lead', 'working_set': []},
        'profiles': {},
        'templates': {
            'lead': {
                'account': 'openai-compat',
                'model': 'dev',
                'composition': 'direct',
                'protocol': 'auto',
                'description': 'Lead',
                'max_tier': 'mutate',
                'tools': [],
                'spawns': [],
                'may_adopt': False,
                'delegation': 'explicit',
                'requires_native_mint': False,
                'show_model': False,
            }
        },
        'openai_compat': {'base_url': base_url, 'context_window': 131072},
        'prompts': {'variant': 'parity'},
        'tools': {
            'web_search_max_uses': 1,
            'web_search_allowed_domains': [],
            'web_search_blocked_domains': [],
            'x_search_allowed_handles': [],
        },
        'principals': ['local@localhost'],
        'subagents': False,
        'max_model_rounds': 16,
        'compaction_enabled': False,
    }


def fingerprint():
    if sys.platform == 'darwin':
        info = subprocess.check_output(['ioreg', '-rd1', '-c', 'IOPlatformExpertDevice'], text=True)
        match = re.search(r'"IOPlatformUUID" = "([^"]+)"', info)
        if not match:
            raise SystemExit('ioreg did not report IOPlatformUUID; cannot pair the runner')
        machine = match[1]
    else:
        machine = Path('/etc/machine-id').read_text().strip()
        if not machine:
            raise SystemExit('empty /etc/machine-id; cannot pair the runner')
    return hashlib.sha256(machine.lower().encode()).hexdigest()


def address():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return f'127.0.0.1:{sock.getsockname()[1]}'


def wait_for(label, probe, processes):
    end = time.monotonic() + 20
    while time.monotonic() < end:
        for process in processes:
            if process.poll() is not None:
                raise SystemExit(
                    f'{process.args[0]} exited during {label}; retry with --keep to inspect logs'
                )
        try:
            if result := probe():
                return result
        except (OSError, subprocess.CalledProcessError):
            pass
        time.sleep(0.2)
    raise SystemExit(f'timed out waiting for {label}; retry with --keep to inspect logs')


def sandbox(args, root, binaries, stack):
    home = root / '.plak'
    home.mkdir()
    workspace = args.workspace or root / 'scratch'
    if not args.workspace:
        workspace.mkdir()
    client_config = root / 'config/plak/config.toml'
    env = dict(
        PLAK_CONFIG=client_config,
        PATH=os.environ['PATH'],
        HOME=root,
        PLAK_HOME=home,
        TMPDIR=root,
        XDG_CONFIG_HOME=root / 'config',
        XDG_STATE_HOME=root / 'state',
        XDG_RUNTIME_DIR=root,
    )
    log = stack.enter_context((root / 'services.log').open('ab'))
    processes = set()
    gateway, host, runner, client = [binaries / name for name in NAMES]
    if args.provider_port:
        env['PLAK_TEST_PROVIDER_PORT'] = str(args.provider_port)
        env['PLAK_TEST_GATEWAY_ANTHROPIC_PORT'] = str(args.provider_port)

    def run(*cmd):
        return subprocess.check_output(
            cmd, env=env, cwd=root, text=True, stderr=log, timeout=15
        ).strip()

    def stop(process):
        if process not in processes:
            return
        processes.remove(process)
        # A service may have exited while a child still holds its sockets.
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait()

    def start(*cmd):
        process = subprocess.Popen(
            cmd, env=env, cwd=root, stdout=log, stderr=log, start_new_session=True
        )
        processes.add(process)
        stack.callback(stop, process)
        return process

    def drain(binary, process):
        if process.poll() is None:
            run(binary, 'drain')
            process.wait(20)

    upstream = args.gateway_url
    if not upstream:
        server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), FakeChat))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        upstream = f'http://127.0.0.1:{server.server_port}/v1'
    gw = address()
    run(gateway, 'init', '--tcp', gw)
    with (home / 'gateway.toml').open('a') as config:
        config.write(f'\n[openai_compat]\nbase_url = {json.dumps(upstream)}\n')
    gateway_process = start(gateway, 'serve')
    wait_for('gateway', lambda: run(gateway, 'check'), processes)
    stack.callback(drain, gateway, gateway_process)

    listen = address()
    url = f'http://{listen}'
    home_id = str(uuid.uuid4())
    summary = run(
        host,
        'init',
        '--listen',
        listen,
        '--web-origin',
        url,
        '--home-id',
        home_id,
        '--deployment',
        'private',
        '--gateway-url',
        f'http://{gw}',
        *(['--assets-dir', args.assets_dir] if args.assets_dir else []),
    )
    match = re.search(r'runner_edge_public_key: (\S+)', summary)
    if not match:
        raise SystemExit('plak-host init did not report a runner edge public key')
    host_key = match[1]
    config = home / 'host'
    sock = config / 'state/admin.sock'
    relays = ['openai-compat', *(['claude', 'codex', 'grok'] if args.provider_port else [])]
    run(
        gateway,
        'caller',
        'add',
        'dev-host',
        '--source',
        '127.0.0.1/32',
        *(f'--relay={account}' for account in relays),
        '--key-out',
        config / 'gateway.key',
    )
    for role, principal in [('user', 'local@localhost'), ('owner', 'operator')]:
        token = run(host, 'token', 'add', '--name', role, '--principal', principal, '--role', role)
        (root / role).write_text(token + '\n')

    def admin(path, *options):
        return run(
            'curl',
            '-q',
            '-sf',
            '--unix-socket',
            sock,
            '-H',
            'Content-Type: application/json',
            *options,
            f'http://localhost/admin/{path}',
        )

    def serve():
        process = start(host, 'serve')
        wait_for('host', lambda: admin('gateway/status'), processes)
        stack.callback(drain, host, process)
        return process

    first = serve()
    (root / 'settings.json').write_text(json.dumps(settings(upstream)))
    admin('settings', '-X', 'PUT', '-H', 'If-Match: "0"', '--data-binary', '@settings.json')
    relay = f'ws://{listen}/v1/private/{fingerprint()}/{home_id}'
    key = home / 'edge/runner.key'
    key.parent.mkdir()
    public = run(runner, 'edge-key', 'generate', key)
    (home / 'runner').mkdir(exist_ok=True)
    (home / 'runner/runner.toml').write_text(
        f'roots = [{json.dumps(str(workspace), ensure_ascii=False)}]\n[edge]\nurl = "{relay}"\n'
        f'key_file = "{key}"\ntoken_file = "{config}/runner-relay.token"\n'
    )
    run(runner, 'allow', home_id, '--edge-key', host_key)
    start(runner, 'connect', '--edge')
    stack.callback(run, runner, 'stop')
    request = json.dumps({'relay': relay, 'runner_key': public})
    pair = json.loads(
        wait_for('runner pairing', lambda: admin('runners/dev/pair', '-d', request), processes)
    )
    # The host loads its proven runner table only at startup.
    drain(host, first)
    stop(first)
    with (config / 'host.toml').open('a') as out:
        out.write(
            f'\n[runners.dev]\nrelay = "{relay}"\nrunner_key = "{public}"\n'
            f'runner_id = "{pair["runner_id"]}"\nmachine_id = "{pair["pin"]["machine"]}"\n'
        )
    serve()
    user = root / 'user'

    def status(service):
        connection = HTTPConnection(listen, timeout=3)
        try:
            connection.request(
                'GET',
                f'/api/{service}/status',
                headers={'Authorization': 'Bearer ' + user.read_text().strip()},
            )
            response = connection.getresponse()
            if response.status != 200:
                return {}
            return json.load(response)
        finally:
            connection.close()

    wait_for('gateway status', lambda: status('gateway').get('gateway') == 'reachable', processes)
    wait_for(
        'runner online',
        lambda: any(r['online'] is True for r in status('runners').get('runners', [])),
        processes,
    )
    add = [
        client,
        'host',
        'add',
        'dev',
        url,
        '--bearer-file',
        user,
        '--machine',
        'dev',
        '--workspace',
        workspace,
        '--default',
    ]
    run(*add)
    run(client, 'status')
    if args.smoke and not args.gateway_url:
        if 'Hello from dev-host!' not in run(client, 'run', 'hello'):
            raise SystemExit('fake upstream reply missing')
    print(
        f'Host: {url}\nUser: {user}\nOwner: {root}/owner\nAdmin socket: {sock}\n'
        f'Runner: dev (online) workspace: {workspace}'
    )
    print(f'export PLAK_CONFIG={client_config} && {shlex.join(map(str, add))}')
    print(
        f'''printf 'Authorization: Bearer %s\\n' "$(cat {user})" | curl -q --noproxy 127.0.0.1 -H @- {url}/api/runners/status''',
        flush=True,
    )
    if not args.smoke:
        while all(process.poll() is None for process in processes):
            time.sleep(0.5)
        raise SystemExit('service exited unexpectedly')


NAMES = ['plak-gateway', 'plak-host', 'plak-runner', 'plak']


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--build', action=argparse.BooleanOptionalAction, default=True)
    for flag in ['release', 'keep', 'smoke']:
        parser.add_argument('--' + flag, action='store_true')
    parser.add_argument('--workspace', type=Path)
    parser.add_argument('--assets-dir', type=Path, help='web build for the host to serve')
    parser.add_argument(
        '--gateway-url',
        help='OpenAI-compatible upstream base URL for the local gateway (default: loopback fake)',
    )
    parser.add_argument(
        '--provider-port',
        type=int,
        help='loopback port of a scripted provider for sign-ins and Claude (builds the gateway with test-support)',
    )
    args = parser.parse_args()
    for name in ['workspace', 'assets_dir']:
        if path := getattr(args, name):
            setattr(args, name, path.resolve())
            if not path.is_dir():
                parser.error(f'{name} must be an existing directory')
    binaries = Path(os.environ.get('CARGO_TARGET_DIR', 'target')).resolve() / (
        'release' if args.release else 'debug'
    )
    if args.build:
        cmd = ['cargo', 'build', '--locked'] + (['--release'] if args.release else [])
        scripted = args.provider_port is not None
        for name in NAMES[scripted:]:
            cmd.extend(['--bin', name])
        subprocess.run(cmd, check=True)
        if scripted:
            # Alone, so that no other program gets the feature.
            cmd = cmd[: cmd.index('--bin')] + ['-p', NAMES[0], '--features', 'test-support']
            subprocess.run(cmd, check=True)
    elif not all(os.access(binaries / name, os.X_OK) for name in NAMES):
        parser.error(f'missing binaries in {binaries}; rerun without --no-build')
    os.umask(0o077)

    def interrupt(*_):
        raise KeyboardInterrupt

    signals = (signal.SIGHUP, signal.SIGTERM, signal.SIGINT)
    for sig in signals:
        signal.signal(sig, interrupt)
    with ExitStack() as stack:
        # Short physical paths fit Darwin's Unix socket limit and avoid /tmp symlinks.
        root = Path(tempfile.mkdtemp(prefix='plak-', dir='/tmp')).resolve()
        if args.keep:
            print(f'Keeping {root}', flush=True)
        else:
            stack.callback(shutil.rmtree, root)
        try:
            sandbox(args, root, binaries, stack)
        except KeyboardInterrupt:
            if args.smoke:
                raise SystemExit(130)
            return
        finally:
            for sig in signals:
                signal.signal(sig, signal.SIG_IGN)
    if args.smoke:
        print('PASS gateway reachable, runner online, plak status, drain and teardown')


if __name__ == '__main__':
    try:
        main()
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        raise SystemExit(
            f'{error.cmd[0]} {error.cmd[1]} failed; retry with --keep to inspect services.log'
        ) from None
    except OSError as error:
        raise SystemExit(f'dev-host: {error}') from None
