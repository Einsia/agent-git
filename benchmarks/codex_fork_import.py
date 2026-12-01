"""Verify a paginated fork against a published parent and an independent branch on fleet dev."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import uuid

from codex_first_import import compare, verify_publication


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--agit', required=True)
    parser.add_argument('--seed-agit', help='CLI release used to import and publish the parent')
    parser.add_argument('--reproduce-agit', help='CLI release expected to refuse the projected parent')
    parser.add_argument('--repo', required=True, help='Fresh fleet-dev-test repository slug')
    args = parser.parse_args()
    if (os.environ.get('AGIT_HUB_URL') != 'https://dev.agent-git.com' or
            not args.repo.startswith('fleet-dev-test/') or not os.environ.get('AGIT_HOME')):
        parser.error('Use an isolated fleet-dev-test home on dev')
    home = Path(os.environ['AGIT_HOME'])
    parent, intermediate, child = (str(uuid.uuid4()) for _ in range(3))
    with tempfile.TemporaryDirectory() as temporary:
        work = Path(temporary).resolve()
        runtime = work / 'codex'
        sessions = runtime / 'sessions/2026/01/01'
        sessions.mkdir(parents=True)

        def rollout(session):
            return sessions / f'rollout-2026-01-01T00-00-00-{session}.jsonl'

        def environment(session):
            return {**os.environ, 'AGIT_HOME': str(home), 'CODEX_HOME': str(runtime), 'CODEX_THREAD_ID': session}

        def run(session, *arguments):
            binary = args.seed_agit if session == parent and arguments[0] in ('import', 'push') else args.agit
            subprocess.run([binary or args.agit, *arguments], cwd=work, check=True, env=environment(session))

        def git(*arguments):
            return subprocess.check_output(['git', '-C', home / 'repos' / args.repo, *arguments], text=True).strip()

        ordinal = 0

        def record(stream, kind, padding=0, **payload):
            nonlocal ordinal
            value = {'ordinal': ordinal, 'type': kind, 'timestamp': '2026-01-01T00:00:00Z', 'payload': payload}
            stream.write(json.dumps(value, separators=(',', ':')).encode() + b' ' * padding + b'\n')
            ordinal += 1

        def message(stream, text, origin='user.text'):
            record(stream, 'response_item', type='message', role='user', content=[{'type': 'input_text', 'text': text}],
                   internal_chat_message_metadata_passthrough={'content_item_kinds': [origin]})

        def turn(stream, marker, bulk=False):
            record(stream, 'event_msg', type='task_started', turn_id=marker)
            message(stream, marker)
            if bulk:
                for index in range(32):
                    record(stream, 'response_item', padding=512 * 1024, type='message', role='assistant', content=[{
                        'type': 'output_text', 'text': f'{marker}.{index} ' + 'ordinary conversation text ' * 20}])
            record(stream, 'event_msg', type='task_complete', turn_id=marker)

        def publish(branch, session, expected):
            destination = f'{args.repo}@{branch}'
            exported = work / f'{session}-{branch}.jsonl'
            run(session, 'export', destination, '-o', str(exported))
            count, digest = compare(expected, exported, expected.stat().st_size)
            run(session, 'push', destination, '--yes')
            tip = git('rev-parse', branch)
            claim = json.loads(git('show', f'{tip}:session/meta.json'))['session']
            remote = verify_publication(expected, home, args.repo, branch, claim,
                                        lambda row: row['payload'].get('internal_chat_message_metadata_passthrough', {}).get('content_item_kinds') != ['environment_context'])
            print(f'{branch}: {tip}, {count} native records in order, SHA-256 {digest}', flush=True)
            return remote

        with rollout(parent).open('xb') as stream:
            record(stream, 'session_meta', id=parent, cwd=str(work), source='cli')
            record(stream, 'event_msg', type='task_started', turn_id='steered')
            message(stream, '<environment_context>synthetic context</environment_context>', 'environment_context')
            for index in range(5):
                message(stream, f'Parent user message {index}')
            record(stream, 'event_msg', type='task_complete', turn_id='steered')
        archive = args.repo + '@archive'
        run(parent, 'import', parent, '--from', 'codex', '--into', archive, '--independent', '--yes')
        seed = publish('archive', parent, rollout(parent))
        seed_bytes = rollout(parent).stat().st_size
        clean = work / 'reader'
        clean.mkdir()
        shutil.copytree(home / 'credentials', clean / 'credentials')
        shutil.copy2(home / 'config.json', clean / 'config.json')
        home = clean
        run(parent, 'clone', archive, '--no-bind', '--yes')
        run(parent, 'export', args.repo + '@' + seed, '-o', str(work / 'published-seed.jsonl'))
        with rollout(parent).open('ab') as stream:
            while stream.tell() <= 512 * 1024**2:
                turn(stream, f'Inherited {ordinal}', bulk=True)
        boundary = ordinal
        for ancestor, fork_id in [(parent, intermediate), (intermediate, child)]:
            with rollout(fork_id).open('xb') as stream:
                record(stream, 'session_meta', id=fork_id, cwd=str(work), source='cli', history_mode='paginated',
                       forked_from_id=ancestor, forked_from_ordinal_exclusive=boundary, history_base={
                           'thread_id': ancestor, 'end_ordinal_exclusive': boundary,
                           'end_byte_offset': rollout(ancestor).stat().st_size})
                boundary = ordinal
        with rollout(child).open('ab') as stream:
            record(stream, 'event_msg', type='task_started', turn_id='tool-run')
            message(stream, 'Fork child message')
            for index in range(32):
                record(stream, 'response_item', type='function_call', name='exec_command', arguments='{}', call_id=f'call-{index}')
                record(stream, 'response_item', type='function_call_output', call_id=f'call-{index}',
                       output=f'Synthetic tool log {index}\n' + 'ordinary tool output line\n' * 4096)
            record(stream, 'event_msg', type='task_complete', turn_id='tool-run')
        for branch, choice in [('archive', ['--onto', seed]), ('independent', ['--independent'])]:
            command = ['import', child, '--from', 'codex', '--into', args.repo + '@' + branch, *choice, '--yes']
            if branch == 'archive':
                if args.reproduce_agit:
                    rejected = subprocess.run([args.reproduce_agit, *command], cwd=work, env=environment(child), capture_output=True)
                    if not rejected.returncode or b'Codex source does not identify the projected archive' not in rejected.stderr + rejected.stdout or git('rev-parse', branch) != seed:
                        raise ValueError('Expected the previous release to refuse the unchanged archive')
                    print('Previous release refused the projected archive; seed tip retained', flush=True)
                trace = work / 'git-trace.jsonl'
                with subprocess.Popen([args.agit, *command], cwd=work, env={**environment(child), 'GIT_TRACE2_EVENT': str(trace)}) as importing:
                    with trace.open('a+') as events:
                        events.seek(0)
                        while importing.poll() is None:
                            if any('"name":"commit-tree"' in event for event in events):
                                with rollout(child).open('ab') as stream:
                                    turn(stream, 'Appended during parent scan')
                                break
                            time.sleep(0.05)
                        else:
                            raise ValueError('No in-flight write during import')
                    if importing.wait() != 0:
                        raise ValueError('Import did not recover from the in-flight write')
            else:
                run(child, *command, '--max-executions', '1')
                first = git('rev-parse', branch)
                run(child, 'import', child, '--from', 'codex', '--into', args.repo + '@' + branch, '--yes')
                git('merge-base', '--is-ancestor', first, branch)
            expected = work / f'{branch}-expected.jsonl'
            with expected.open('xb') as stream, rollout(parent).open('rb') as base, rollout(child).open('rb') as fork:
                base.readline()
                child_header = fork.readline()
                if branch == 'archive':
                    stream.write((work / 'published-seed.jsonl').read_bytes())
                    base.seek(seed_bytes)
                else:
                    stream.write(child_header)
                shutil.copyfileobj(base, stream)
                shutil.copyfileobj(fork, stream)
            if branch == 'archive':
                git('merge-base', '--is-ancestor', seed, branch)
            with rollout(parent).open('rb') as base, rollout(child).open('rb') as fork:
                digest = hashlib.sha256(fork.readline())
                base.readline()
                length = fork.tell()
                for segment in (base, fork):
                    for block in iter(lambda: segment.read(1024 * 1024), b''):
                        digest.update(block)
                        length += len(block)
            checkpoint = json.loads((home / 'store/codex' / f'{child}.json').read_bytes())['native_checkpoint']
            if (checkpoint['tip'], checkpoint['bytes'], checkpoint['sha256']) != (git('rev-parse', branch), length, digest.hexdigest()):
                raise ValueError('Checkpoint differs from the completed fork after the concurrent append')
            publish(branch, child, expected)


if __name__ == '__main__':
    main()
