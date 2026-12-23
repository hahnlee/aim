#!/usr/bin/env python3
"""Prepare, run sequentially and compare the pinned M4 CTS gate's official XML."""
import argparse
import collections
import fcntl
import datetime
import hashlib
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
import importlib.util
_host_spec = importlib.util.spec_from_file_location('cts_host_tools', Path(__file__).parent / 'lib/cts_host_tools.py')
cts_host_tools = importlib.util.module_from_spec(_host_spec)
_host_spec.loader.exec_module(cts_host_tools)
_bundle_spec = importlib.util.spec_from_file_location('cts_runtime_bundle', Path(__file__).parent / 'lib/cts_runtime_bundle.py')
cts_runtime_bundle = importlib.util.module_from_spec(_bundle_spec)
_bundle_spec.loader.exec_module(cts_runtime_bundle)

ROOT = Path(__file__).resolve().parent.parent
HARNESS = ROOT / '_build/cts-tradefed/android-cts'
MANIFEST = ROOT / 'tools/cts-pm-modules.json'


def modules():
    return json.loads(MANIFEST.read_text())['modules']


def pins(file):
    for line in (ROOT / 'upstream' / file).read_text().splitlines():
        if line.startswith('"'):
            yield line.strip('"').split('|')


def digest(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def prepare():
    """Only materialize pinned inputs; do not authorize, install or start a guest."""
    wanted = {m['name'] for m in modules() if m['kind'] != 'host'}
    count = 0
    for entry, sha in pins('cts.lock'):
        parts = entry.split('/')
        if len(parts) < 4 or parts[2] not in wanted:
            continue
        source = ROOT / '_build/cts' / parts[-1]
        if not source.is_file() or digest(source) != sha:
            raise ValueError(f'missing or corrupt pinned device input: {entry}')
        target = HARNESS.parent / entry
        if target.exists():
            if not target.is_file() or digest(target) != sha:
                raise ValueError(f'harness input differs: {target}')
        else:
            target.parent.mkdir(parents=True, exist_ok=True)
            target.symlink_to(source.resolve())
        count += 1
    for entry, sha in pins('cts-tradefed.lock'):
        path = HARNESS.parent / entry
        if not path.is_file() or digest(path) != sha:
            raise ValueError(f'missing or corrupt pinned harness input: {entry}')
    for module in modules():
        if not (HARNESS / 'testcases' / module['name'] / (module['name'] + '.config')).is_file():
            raise ValueError(f'missing config for {module["name"]}')
    return count


def xml_complete(rows):
    def complete(module):
        try:
            total = int(module['declared_total'] or -1)
        except (TypeError, ValueError):
            return False
        return module['done'] and bool(module['tests']) and total == len(module['tests'])
    return bool(rows) and all(complete(module) for module in rows)


def summarize(path, data=None):
    tree = ET.fromstring(data) if data is not None else ET.parse(path).getroot()
    if (tree.tag != 'Result' or tree.attrib.get('suite_name') != 'CTS'
            or tree.attrib.get('suite_version') != '16_r1'
            or tree.attrib.get('suite_build_number') != '13467367'):
        raise ValueError(f'not pinned CTS16_r1 official result XML: {path}')
    rows = []
    for module in tree.findall('Module'):
        name, abi = module.attrib['name'], module.attrib.get('abi', '')
        counts = collections.Counter()
        tests = []
        for case in module.findall('TestCase'):
            for test in case.findall('Test'):
                key = (case.attrib['name'], test.attrib['name'])
                status = test.attrib.get('result', 'not_executed')
                counts[status] += 1
                tests.append({'class': key[0], 'name': key[1], 'result': status,
                              'failure': '\n'.join((n.text or '') for n in test.findall('.//StackTrace'))})
        identities = [(t['class'], t['name']) for t in tests]
        if len(set(identities)) != len(identities):
            raise ValueError(f'duplicate test identity: {name}/{abi}')
        rows.append({'name': name, 'abi': abi, 'done': module.attrib.get('done') == 'true',
                     'declared_total': module.attrib.get('total_tests'),
                     'counts': dict(counts), 'tests': tests})
    return {'path': str(path), 'release': tree.attrib['suite_version'],
            'command': tree.attrib.get('command_line_args'), 'modules': rows,
            'counts': dict(collections.Counter(test['result'] for module in rows for test in module['tests'])),
            'complete': xml_complete(rows),
            'invocation': {'devices': [device.strip() for device in tree.attrib.get('devices', '').split(',') if device.strip()],
                           'start_ms': int(tree.attrib['start']) if tree.attrib.get('start', '').isdigit() else None,
                           'end_ms': int(tree.attrib['end']) if tree.attrib.get('end', '').isdigit() else None,
                           'build_commands': [build.attrib['command_line_args'] for build in tree.findall('Build')
                                              if 'command_line_args' in build.attrib]}}


def result_for(module, before, scope, results_root=None):
    """Bind official results to this wrapper's command, device and lifetime."""
    results_root = Path(results_root) if results_root is not None else HARNESS / 'results'
    if scope['finished_ms'] < scope['started_ms']:
        raise ValueError('wrapper invocation clock moved backwards')
    candidates = []
    for path in results_root.glob('*/test_result.xml'):
        if path.parent.is_symlink() or str(path.parent) in before:
            continue
        try:
            result = summarize(path)
        except (ValueError, OSError, ET.ParseError) as error:
            raise ValueError(f'{module}: cannot bind new official XML {path}: {error}') from error
        if shlex.split(result['command'] or '') != scope['command']:
            continue
        invocation = result['invocation']
        if invocation['devices'] != [scope['serial']]:
            continue
        start, end = invocation['start_ms'], invocation['end_ms']
        if (start is None or end is None or end < start
                or start < scope['started_ms'] or end > scope['finished_ms']):
            continue
        if any(shlex.split(command) != scope['command'] for command in invocation['build_commands']):
            continue
        candidates.append(path)
    if len(candidates) != 1:
        raise ValueError(f"{module}: expected one new official XML for {scope['serial']}, found {len(candidates)}")
    return candidates[0]


def save(path, value):
    temp = path.with_suffix(path.suffix + '.partial')
    temp.write_text(json.dumps(value, indent=2) + '\n')
    temp.replace(path)


RUNTIME_FILES = ('linux-run', 'guest-init', 'aim-display', 'aim-binderd', 'aim-lock-holder', 'aim-pty-holder')


def runtime_pins(executable):
    result = {}
    for name in RUNTIME_FILES:
        path = executable.parent / name
        if not path.is_file() or not os.access(path, os.X_OK):
            raise ValueError('missing runtime sibling: ' + str(path))
        result[name] = digest(path)
    return result


def execution_tools(args):
    tools = {}
    for name, value, version_args in (('java', args.cts_java, ['-version']),
                                      ('adb', args.cts_adb, ['version']),
                                      ('aapt2', args.cts_aapt2, ['version'])):
        path = value.resolve(strict=True)
        if path.name != name or not path.is_file() or not os.access(path, os.X_OK):
            raise ValueError('invalid selected CTS executable: ' + name)
        version = subprocess.run([str(path), *version_args], capture_output=True, timeout=15)
        if version.returncode != 0:
            raise ValueError('selected executable version failed: ' + name)
        text = (version.stdout + version.stderr).decode('utf-8', errors='strict')
        if name == 'java' and 'version "21.' not in text:
            raise ValueError('CTS requires selected JDK21')
        tools[name] = {'path': str(path), 'sha256': digest(path), 'version': text}
    owner = args.cts_owner.resolve(strict=True)
    if owner.name != 'aim-cts-owner' or not owner.is_file() or not os.access(owner, os.X_OK):
        raise ValueError('normal primary aim-cts-owner executable required')
    tools['owner'] = {'path': str(owner), 'sha256': digest(owner)}
    return tools


def revalidate_execution(provenance):
    if runtime_pins(Path(provenance['linux_run'])) != provenance['runtime_files_sha256']:
        raise ValueError('retained runtime generation changed')
    for name, record in provenance['execution_tools'].items():
        path = Path(record['path'])
        if not path.is_file() or digest(path) != record['sha256']:
            raise ValueError('selected executable changed: ' + name)
    selection = provenance['cts_host_tools']
    directory = Path(selection['directory'])
    if digest(directory / 'provenance.json') != selection['provenance_sha256'] or digest(directory / 'validation.json') != selection['validation_sha256']:
        raise ValueError('Darwin host-tool receipts changed')
    for name, sha in selection['components'].items():
        if digest(directory / name) != sha:
            raise ValueError('Darwin host-tool component changed: ' + name)
    cts_runtime_bundle.validate(provenance['wrapper_bundle']['directory'])


def compare_provenance(original, native):
    for key in ('release', 'campaign_script_sha256', 'linux_run_sha256', 'runtime_files_sha256', 'cts_host_tools', 'execution_tools'):
        if not original.get(key) or original[key] != native.get(key):
            raise ValueError('baseline/native provenance differs or is missing: ' + key)
    left = original.get('wrapper_bundle', {}).get('identity')
    right = native.get('wrapper_bundle', {}).get('identity')
    if not left or left != right:
        raise ValueError('baseline/native wrapper generation differs or is missing')


def validate_owner_receipt(path, command, pid, executable_sha256):
    receipt = json.loads(path.read_text())
    if receipt.get('schema') != 'AIM_CTS_OWNER1' or receipt.get('cleanup') != 'complete':
        raise ValueError('owned process cleanup incomplete or unproven')
    if receipt.get('supervisor_pid') != pid or receipt.get('helper_sha256') != executable_sha256 or receipt.get('wrapper_argv') != command[command.index('--') + 1:]:
        raise ValueError('foreign owned process cleanup receipt')
    if receipt.get('uncertainties') != [] or receipt.get('remaining_owned') != []:
        raise ValueError('owned process cleanup retained uncertainty or live process')
    births = receipt.get('processes')
    if not isinstance(births, list) or not births:
        raise ValueError('owned process cleanup lacks kernel births')
    for birth in births:
        if not isinstance(birth, dict) or not isinstance(birth.get('pid'), int) or birth['pid'] <= 0 or not isinstance(birth.get('start_seconds'), int) or birth['start_seconds'] <= 0 or not isinstance(birth.get('start_microseconds'), int) or not 0 <= birth['start_microseconds'] < 1000000 or birth.get('terminal') is not True:
            raise ValueError('owned process cleanup birth/terminal evidence invalid')
    if receipt.get('jvm_identity') not in [{k: birth[k] for k in ('pid', 'start_seconds', 'start_microseconds')} for birth in births]:
        raise ValueError('actual direct JVM exec identity missing')
    return receipt


def persisted_owner_receipt(campaign, row, directory):
    """Recheck the process evidence attached to one retained module attempt."""
    tools = campaign['execution_tools']
    for name, record in tools.items():
        if digest(Path(record['path'])) != record['sha256']:
            raise ValueError('current selected executable differs: ' + name)
    scope = row.get('invocation_scope', {})
    pid = scope.get('wrapper_pid')
    if type(pid) is not int or pid <= 0:
        raise ValueError('owner proof lacks the actual invocation supervisor PID')
    started, finished = scope.get('started_ms'), scope.get('finished_ms')
    if type(started) is not int or type(finished) is not int or not 0 < started <= finished:
        raise ValueError('owner proof lacks the recorded invocation time bounds')
    module = row['module']
    args = argparse.Namespace(port=campaign['port'], cts_args=campaign['cts_args'],
                              host_tool_selection=campaign.get('cts_host_tools'))
    if scope.get('command') != invocation_command(module, args) or scope.get('serial') != f"127.0.0.1:{campaign['port']}":
        raise ValueError('owner proof invocation scope differs')
    log = Path(row['log'])
    receipt_path = log.with_suffix('.owner.json')
    if log.parent.resolve() != directory.resolve() or receipt_path.is_symlink():
        raise ValueError('owner receipt is outside its campaign or linked')
    receipt_path = receipt_path.resolve(strict=True)
    if receipt_path.parent != directory.resolve() or row.get('owner_receipt_sha256') != digest(receipt_path):
        raise ValueError('owner receipt hash differs or is missing')
    bundle = campaign['wrapper_bundle']
    if row.get('wrapper_bundle_identity') != bundle['identity']:
        raise ValueError('owner proof wrapper generation differs')
    base = Path(bundle['directory'])
    selected = [value for name in ('java', 'adb', 'aapt2')
                for value in ['--cts-' + name, tools[name]['path']]]
    shell = ['--linux-run', campaign['linux_run'], *runtime_arguments(campaign)]
    if campaign.get('cts_host_tools') and module == cts_host_tools.MODULE:
        shell += ['--cts-host-toolsdir', campaign['cts_host_tools']['directory']]
    wrapper = [str(base / 'tools/cts-tradefed.sh'), *selected,
               '--repository-root', bundle['manifest']['root'], '--image', campaign['image'],
               '--guest-shell', str(base / 'tools/guest-shell.sh'),
               '--host-tool-helper', str(base / 'tools/lib/cts_host_tools.py'),
               '--harness', str(base / 'harness/android-cts'), *shell,
               campaign['data'], str(campaign['port']), '-m', module, *campaign['cts_args']]
    command = [tools['owner']['path'], '--receipt', str(log.with_suffix('.owner.json')),
               '--adb', tools['adb']['path'], '--server-port', str(campaign['port'] + 1),
               '--java', tools['java']['path'], '--', *wrapper]
    if row.get('wrapper_command') != command:
        raise ValueError('owner proof command differs from selected campaign inputs')
    receipt = validate_owner_receipt(receipt_path, command, pid, tools['owner']['sha256'])
    for birth in receipt['processes']:
        birth_ms = birth['start_seconds'] * 1000 + birth['start_microseconds'] // 1000
        if not started <= birth_ms <= finished:
            raise ValueError('owner process birth is outside the recorded invocation')
    return receipt


def runtime_arguments(campaign):
    return ['--runtime', campaign['guest_runtime']] if campaign.get('guest_runtime') else []


def campaign_provenance(args):
    receipt = args.image / '.overlay-receipt'
    if not receipt.is_file():
        raise ValueError('campaign requires the actual derived image overlay receipt')
    provenance = {'label': args.label, 'release': '16_r1', 'image': str(args.image.resolve()),
            'data': str(args.data.resolve()), 'port': args.port, 'cts_args': args.cts_args,
            'manifest_sha256': digest(MANIFEST), 'modules': [m['name'] for m in modules()],
            'image_receipt_sha256': digest(receipt)}
    provenance['campaign_script_sha256'] = digest(Path(__file__))
    provenance['execution_tools'] = execution_tools(args)
    if args.linux_run is not None:
        executable = args.linux_run.resolve(strict=True)
        if not os.access(executable, os.X_OK):
            raise ValueError('--linux-run requires an executable path')
        provenance.update(linux_run=str(executable), linux_run_sha256=digest(executable),
                          runtime_files_sha256=runtime_pins(executable))
    if getattr(args, 'runtime', None) is not None:
        runtime = args.runtime.resolve(strict=True)
        if not (runtime / 'path-map').is_file():
            raise ValueError(f'--runtime is not a running guest\'s runtime directory: {runtime}')
        provenance['guest_runtime'] = str(runtime)
    if getattr(args, 'cts_host_toolsdir', None) is not None:
        if any('module-dir-path' in value for value in args.cts_args):
            raise ValueError('conflicting module-dir-path selection')
        provenance['cts_host_tools'] = cts_host_tools.stage(args.cts_host_toolsdir, ROOT, HARNESS)
    return provenance


def invocation_command(module, args):
    return ['cts', '-s', f'127.0.0.1:{args.port}', '--skip-device-info',
            '--skip-preconditions', '-m', module, *args.cts_args,
            *cts_host_tools.arguments(getattr(args, 'host_tool_selection', None), module)]


def validate_result(result, module, args):
    expected = invocation_command(module, args)
    if shlex.split(result['command'] or '') != expected:
        raise ValueError(f'{module}: official XML command differs from the full campaign invocation')
    rows = result['modules']
    if not rows or not any(m['name'] == module for m in rows):
        raise ValueError(f'{module}: official XML lacks the requested module')
    for row in rows:
        name = row['name']
        if name != module and not name.startswith(module + '[') and not name.startswith(module + ' ['):
            raise ValueError(f'{module}: official XML includes foreign module {name}')
    return all(m['done'] and m['tests']
               and int(m['declared_total'] or -1) == len(m['tests'])
               and all(t['result'] in ('pass', 'fail') for t in m['tests']) for m in rows)


def resume_state(args, provenance):
    state = json.loads((args.output / 'campaign.json').read_text())
    if state.get('wrapper_bundle', {}).get('directory'):
        cts_runtime_bundle.validate(state['wrapper_bundle']['directory'])
    for key in ('linux_run', 'linux_run_sha256', 'guest_runtime', 'cts_host_tools', 'wrapper_bundle'):
        if state.get(key) != provenance.get(key):
            raise ValueError(f'resume provenance differs: {key}')
    for key, value in provenance.items():
        old = state.get(key)
        if key in ('image', 'data') and old is not None:
            old = str(Path(old).resolve())
        if old != value:
            raise ValueError(f'resume provenance differs: {key}')
    seen = set()
    for row in state['runs']:
        module = row['module']
        if module not in provenance['modules'] or module in seen:
            raise ValueError(f'unexpected or duplicate campaign module: {module}')
        seen.add(module)
        if row['status'] != 'recorded':
            continue
        try:
            persisted_owner_receipt(state, row, args.output)
        except (ValueError, OSError, KeyError, TypeError) as error:
            row['status'] = 'not-run-complete'
            row['error'] = 'owner proof: ' + str(error)
            continue
        xml = Path(row['xml']).resolve()
        if xml.parent != args.output.resolve():
            raise ValueError(f'{module}: result XML is outside this campaign')
        result = summarize(xml)
        sha = digest(xml)
        if row.get('xml_sha256') is not None:
            if row['xml_sha256'] != sha:
                raise ValueError(f'{module}: recorded result XML hash differs')
        else:
            # The running pre-resume runner retained its exact parsed summary.
            # Upgrade only that evidence, never import an arbitrary result XML.
            stored = row.get('summary', {})
            if any(stored.get(k) != result[k] for k in ('release', 'command', 'modules')):
                raise ValueError(f'{module}: legacy XML differs from its recorded summary')
            row['xml_sha256'] = sha
        if not validate_result(result, module, args):
            row['status'] = 'not-run-complete'
    return state


def run(args):
    if args.stop_after is not None and args.stop_after < 1:
        raise ValueError('--stop-after must be positive')
    if args.output.exists() and not args.resume:
        raise ValueError('campaign output already exists; use --resume to validate its provenance')
    if args.resume and not (args.output / 'campaign.json').is_file():
        raise ValueError('--resume requires an existing campaign')
    args.output.mkdir(parents=True, exist_ok=args.resume)
    services = (args.image / 'system/etc/aim/native-services').read_text().splitlines()
    native = {line.split()[0] for line in services if line.strip() and not line.lstrip().startswith('#')}
    if ('package' in native) != (args.label == 'native'):
        raise ValueError('image native-services does not match campaign label')
    if any(v.split('=', 1)[0] in ('-m', '--module', '-t', '--test', '--include-filter',
                                  '--exclude-filter', '--retry', '--skip-all-system-status-check',
                                  '--skip-system-status-check') for v in args.cts_args):
        raise ValueError('module/test filtering or retry changes the complete batch scope')
    provenance = campaign_provenance(args)
    provenance['wrapper_bundle'] = cts_runtime_bundle.snapshot(ROOT, HARNESS, args.output / 'wrapper-bundles')
    args.host_tool_selection = provenance.get('cts_host_tools')
    if args.resume:
        state = resume_state(args, provenance)
    else:
        state = dict(provenance, runs=[], started=datetime.datetime.now(datetime.timezone.utc).isoformat())
    prepare()
    save(args.output / 'campaign.json', state)
    completed = 0
    for index, module in enumerate(state['modules']):
        prior = next((r for r in state['runs'] if r['module'] == module), None)
        if prior and prior['status'] == 'recorded':
            continue
        # This explicit request takes effect between module invocations only.
        if (args.output / 'request-stop').exists():
            print('campaign stopped between modules: request-stop', flush=True)
            return 0
        attempt = 1
        stem = f'{index + 1:02d}-{module}'
        while (args.output / f'{stem}-attempt{attempt}.log').exists():
            attempt += 1
        stem += f'-attempt{attempt}'
        log = args.output / (stem + '.log')
        shell_args = ['--linux-run', provenance['linux_run']] if args.linux_run is not None else []
        shell_args += runtime_arguments(provenance)
        if args.host_tool_selection and module == cts_host_tools.MODULE:
            shell_args += ['--cts-host-toolsdir', args.host_tool_selection['directory']]
        revalidate_execution(provenance)
        bundle = cts_runtime_bundle.validate(provenance['wrapper_bundle']['directory'])
        base = Path(bundle['directory'])
        results_root = base / 'harness/android-cts/results'
        before = {str(p) for p in results_root.glob('*') if p.is_dir()}
        selected_tools = [value for name, record in provenance['execution_tools'].items() if name != 'owner'
                          for value in ['--cts-' + name, record['path']]]
        wrapper = [str(base / 'tools/cts-tradefed.sh'), *selected_tools, '--repository-root', str(ROOT), '--image', provenance['image'],
                   '--guest-shell', str(base / 'tools/guest-shell.sh'),
                   '--host-tool-helper', str(base / 'tools/lib/cts_host_tools.py'),
                   '--harness', str(base / 'harness/android-cts'), *shell_args, provenance['data'], str(args.port), '-m', module, *args.cts_args]
        owner_receipt = args.output / (stem + '.owner.json')
        command = [provenance['execution_tools']['owner']['path'], '--receipt', str(owner_receipt),
                   '--adb', provenance['execution_tools']['adb']['path'], '--server-port', str(args.port + 1), '--java', provenance['execution_tools']['java']['path'], '--', *wrapper]
        row = {'module': module, 'log': str(log), 'status': 'not-run-complete',
               'wrapper_bundle_identity': bundle['identity'], 'wrapper_command': command}
        history = list(prior.get('attempts', [])) if prior else []
        if prior:
            history.append({k: v for k, v in prior.items() if k != 'attempts'})
        def record():
            row['attempts'] = history
            state['runs'] = [r for r in state['runs'] if r['module'] != module] + [row]
            save(args.output / 'campaign.json', state)
        scope = {'command': invocation_command(module, args), 'serial': f'127.0.0.1:{args.port}',
                 'started_ms': time.time_ns() // 1_000_000}
        row['invocation_scope'] = scope
        with log.open('x') as output:
            child = subprocess.Popen(command, stdout=output, stderr=subprocess.STDOUT)
            scope['wrapper_pid'] = child.pid
            try:
                code = child.wait(timeout=args.timeout)
            except (subprocess.TimeoutExpired, KeyboardInterrupt):
                # Only our directly spawned supervisor PID; it owns positive child PIDs.
                child.send_signal(signal.SIGTERM)
                child.wait()
                scope['finished_ms'] = time.time_ns() // 1_000_000
                row['wrapper_exit'] = child.returncode
                try:
                    revalidate_execution(provenance)
                except (ValueError, OSError) as error:
                    row['error'] = 'post-invocation provenance: ' + str(error)
                record()
                raise
        scope['finished_ms'] = time.time_ns() // 1_000_000
        row['wrapper_exit'] = code
        try:
            revalidate_execution(provenance)  # Before selecting or crediting official XML.
            owner_receipt = args.output / (stem + '.owner.json')
            validate_owner_receipt(owner_receipt, command, child.pid, provenance['execution_tools']['owner']['sha256'])
            row['owner_receipt_sha256'] = digest(owner_receipt)
            xml = result_for(module, before, scope, results_root)
            result = summarize(xml)
            copied = args.output / (stem + '.xml')
            with copied.open('xb') as output:
                output.write(xml.read_bytes())
            row.update(xml=str(copied), xml_sha256=digest(copied), summary=result)
            if validate_result(result, module, args):
                row['status'] = 'recorded'
        except (ValueError, OSError, ET.ParseError) as error:
            row['error'] = str(error)
        record()
        completed += 1
        print(module, row['status'], flush=True)
        if args.stop_after is not None and completed >= args.stop_after:
            print('campaign stopped between modules: --stop-after', flush=True)
            return 0
    return 0


def compare(original, native):
    expected = {m['name'] for m in modules()}
    def load(path):
        campaign = json.loads((path / 'campaign.json').read_text())
        if set(campaign['modules']) != expected:
            raise ValueError('campaign module scope differs from the current pinned gate')
        if campaign['manifest_sha256'] != digest(MANIFEST):
            raise ValueError('campaign module manifest differs from the current pinned gate')
        values, incomplete, unexecuted, evidence, wrapper_issues = {}, set(), [], [], []
        seen = set()
        for row in campaign['runs']:
            requested = row['module']
            if requested not in expected or requested in seen:
                raise ValueError(f'unexpected or duplicate campaign module: {requested}')
            seen.add(requested)
            issues = []
            if row['status'] != 'recorded': issues.append(f"campaign status: {row['status']}")
            if row.get('wrapper_exit') != 0: issues.append(f"wrapper exit: {row.get('wrapper_exit')}")
            if row.get('error'): issues.append(row['error'])
            try:
                persisted_owner_receipt(campaign, row, path)
            except (ValueError, OSError, KeyError, TypeError) as error:
                issues.append('owner proof: ' + str(error))
            record = {'module': requested, 'campaign_status': row['status'],
                      'wrapper_exit': row.get('wrapper_exit'), 'wrapper_error': row.get('error'),
                      'xml_retained': bool(row.get('xml')), 'xml_complete': False,
                      'invocation_matches': False, 'counts': {}, 'acceptance_complete': False}
            evidence.append(record)
            if not row.get('xml'):
                issues.append('no retained official XML')
                incomplete.add(requested)
                wrapper_issues.append({'module': requested, 'issues': issues})
                continue
            xml = Path(row['xml']).resolve(strict=True)
            if xml.parent != path.resolve():
                raise ValueError(f'{requested}: result XML is outside this campaign')
            data = xml.read_bytes()
            sha = hashlib.sha256(data).hexdigest()
            if row.get('xml_sha256') != sha:
                raise ValueError(f'{requested}: retained result XML hash differs or is missing')
            result = summarize(xml, data)
            rows = result['modules']
            for module in rows:
                name = module['name']
                if name != requested and not name.startswith(requested + '[') and not name.startswith(requested + ' ['):
                    raise ValueError(f'{requested}: official XML includes foreign module {name}')
            command = invocation_command(requested, argparse.Namespace(
                port=campaign['port'], cts_args=campaign['cts_args'],
                host_tool_selection=campaign.get('cts_host_tools')))
            matches = shlex.split(result['command'] or '') == command
            if not matches: issues.append('official XML invocation differs from campaign')
            has_requested = any(module['name'] == requested for module in rows)
            if not has_requested: issues.append('official XML lacks the requested base module')
            if not result['complete']: issues.append('official XML module incomplete')
            record.update(xml=str(xml), xml_sha256=sha, xml_complete=result['complete'],
                          invocation_matches=matches, counts=result['counts'])
            for module in rows:
                for test in module['tests']:
                    key = (module['name'], module['abi'], test['class'], test['name'])
                    if key in values: raise ValueError(f'duplicate campaign result: {key}')
                    values[key] = test['result']
                    if test['result'] not in ('pass', 'fail'): unexecuted.append(key)
            record['acceptance_complete'] = not issues and has_requested and result['complete'] and all(
                test['result'] in ('pass', 'fail') for module in rows for test in module['tests'])
            if not record['acceptance_complete']: incomplete.add(requested)
            if issues: wrapper_issues.append({'module': requested, 'issues': issues})
        incomplete.update(expected - seen)
        return campaign, values, sorted(incomplete), unexecuted, evidence, wrapper_issues
    a, old, ai, au, ae, aw = load(original); b, new, bi, bu, be, bw = load(native)
    if a['label'] != 'original' or b['label'] != 'native' or a['manifest_sha256'] != b['manifest_sha256'] or a['cts_args'] != b['cts_args']:
        raise ValueError('baseline/native labels, module manifest or harness arguments differ')
    compare_provenance(a, b)
    regressions = [key for key in old.keys() & new.keys() if old[key] == 'pass' and new[key] != 'pass']
    changes = [key for key in old.keys() & new.keys() if old[key] != new[key]]
    report = {'regressions': regressions, 'changed_outcomes': changes,
              'missing_native_tests': sorted(old.keys() - new.keys()), 'native_only_tests': sorted(new.keys() - old.keys()),
              'original_incomplete_modules': ai, 'native_incomplete_modules': bi,
              'original_not_run_tests': au, 'native_not_run_tests': bu,
              'original_module_evidence': ae, 'native_module_evidence': be,
              'original_wrapper_issues': aw, 'native_wrapper_issues': bw,
              'counts': {'original': dict(collections.Counter(old.values())), 'native': dict(collections.Counter(new.values()))}}
    report['complete_same_outcomes'] = not any([regressions, changes, report['missing_native_tests'], report['native_only_tests'], ai, bi, au, bu])
    report['native_all_pass'] = bool(new) and not bi and not bu and all(v == 'pass' for v in new.values())
    report['acceptance_pass'] = report['complete_same_outcomes'] and report['native_all_pass']
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__); sub = parser.add_subparsers(dest='action', required=True)
    sub.add_parser('prepare')
    summary = sub.add_parser('summary'); summary.add_argument('xml', type=Path)
    runner = sub.add_parser('run'); runner.add_argument('data', type=Path); runner.add_argument('port', type=int)
    runner.add_argument('--label', choices=['original', 'native'], required=True); runner.add_argument('--image', type=Path, required=True)
    runner.add_argument('--output', type=Path, required=True); runner.add_argument('--timeout', type=int, default=10800)
    runner.add_argument('--linux-run', type=Path, required=True, help='explicit immutable runtime executable for guest shell authorization')
    runner.add_argument('--runtime', type=Path, help="the guest's guest-init --runtime; default: DATA.run")
    runner.add_argument('--cts-host-toolsdir', type=Path, required=True, help='verified Darwin dependency for the staged-install host module')
    runner.add_argument('--cts-java', type=Path, required=True)
    runner.add_argument('--cts-adb', type=Path, required=True)
    runner.add_argument('--cts-aapt2', type=Path, required=True)
    runner.add_argument('--cts-owner', type=Path, required=True)
    runner.add_argument('--resume', action='store_true')
    runner.add_argument('--stop-after', type=int, help='stop after N completed invocations in this run')
    runner.add_argument('--cts-args', nargs=argparse.REMAINDER, default=[])
    diff = sub.add_parser('compare'); diff.add_argument('original', type=Path); diff.add_argument('native', type=Path)
    args = parser.parse_args()
    if args.action == 'prepare': print(json.dumps({'prepared_device_paths': prepare()})); return 0
    if args.action == 'summary': print(json.dumps(summarize(args.xml), indent=2)); return 0
    if args.action == 'run':
        # One campaign per device; hold the lock over all sequential modules.
        lock_path = Path('/tmp') / f'aim-cts-campaign-{args.port}.lock'
        with lock_path.open('a+') as lock:
            try: fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError: raise ValueError('another CTS campaign owns this port')
            return run(args)
    report = compare(args.original, args.native); print(json.dumps(report, indent=2)); return 0 if report['acceptance_pass'] else 1


if __name__ == '__main__':
    try: sys.exit(main())
    except (ValueError, ET.ParseError, OSError) as error: sys.exit(str(error))
