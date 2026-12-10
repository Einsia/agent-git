import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { prepareArchive } from './prepare-windows-test-tools.mjs';

const bytes = Buffer.from('synthetic verified tool archive');
const tool = {
  archive: 'tool.zip',
  sha256: createHash('sha256').update(bytes).digest('hex'),
  cacheDirectory: 'cache',
  url: 'https://example.invalid/tool.zip',
};

async function fixture(t) {
  const root = await mkdtemp(join(tmpdir(), 'agit-test-tools-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const path = join(root, tool.cacheDirectory, `${tool.sha256}-${tool.archive}`);
  await mkdir(dirname(path), { recursive: true });
  return { root, path };
}

test('a verified cache requires no network request', async (t) => {
  const { root, path } = await fixture(t);
  await writeFile(path, bytes);
  assert.equal(await prepareArchive(tool, root, () => assert.fail('unexpected network request')), path);
});

test('corrupt cached bytes are replaced only by a verified response', async (t) => {
  const { root, path } = await fixture(t);
  await writeFile(path, 'corrupt archive');
  await prepareArchive(tool, root, async () => new Response(bytes));
  assert.deepEqual(await readFile(path), bytes);
});

test('a truncated response is retried without appending its bytes', async (t) => {
  const { root, path } = await fixture(t);
  let attempts = 0;
  await prepareArchive(tool, root, async () => new Response(++attempts === 1 ? bytes.subarray(0, 4) : bytes));
  assert.equal(attempts, 2);
  assert.deepEqual(await readFile(path), bytes);
});

test('exhausted download failures do not publish an archive', async (t) => {
  const { root, path } = await fixture(t);
  let attempts = 0;
  await assert.rejects(prepareArchive(tool, root, async () => {
    attempts++;
    return new Response('unavailable', { status: 503 });
  }), /HTTP 503/);
  assert.equal(attempts, 3);
  await assert.rejects(readFile(path), { code: 'ENOENT' });
});

// An exhausted download names the package, its expected digest and the restore steps: `HTTP 404` alone leaves a
// reader nothing to act on. The restore steps chain with `&&`, so a failed download or digest mismatch never reaches
// the upload that would put wrong bytes at the pinned path.
test('an exhausted 404 names the package, its digest and the restore steps', async (t) => {
  const { root, path } = await fixture(t);
  const upstream = 'https://github.com/git-lfs/git-lfs/releases/download/v3.8.0/tool.zip';
  const pinned = { ...tool, upstream, url: 'https://gitlab.invalid/packages/generic/windows-ci-tools/x/tool.zip' };
  const errors = [];
  const original = console.error;
  console.error = (...args) => errors.push(args.join(' '));
  t.after(() => { console.error = original; });
  await assert.rejects(prepareArchive(pinned, root, async () => new Response('missing', { status: 404 })), /HTTP 404/);
  const report = errors.join('\n');
  assert.match(report, /build tool package unavailable: tool\.zip/);
  assert.match(report, new RegExp(`Expected SHA-256: ${tool.sha256}`));
  assert.match(report, /HTTP status: 404/);
  assert.match(report, new RegExp(upstream.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')));
  assert.match(report, /--upload-file/);
  await assert.rejects(readFile(path), { code: 'ENOENT' });
});

test('bytes that do not match the pin are reported as served, and never written', async (t) => {
  const { root, path } = await fixture(t);
  const other = Buffer.from('different bytes');
  const errors = [];
  const original = console.error;
  console.error = (...args) => errors.push(args.join(' '));
  t.after(() => { console.error = original; });
  await assert.rejects(prepareArchive(tool, root, async () => new Response(other)), /checksum mismatch/);
  const report = errors.join('\n');
  assert.match(report, new RegExp(`Served SHA-256: ${createHash('sha256').update(other).digest('hex')}`));
  assert.match(report, new RegExp(`Expected SHA-256: ${tool.sha256}`));
  await assert.rejects(readFile(path), { code: 'ENOENT' });
});
