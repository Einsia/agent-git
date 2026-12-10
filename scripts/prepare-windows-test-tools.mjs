import { createHash } from 'node:crypto';
import { execFile } from 'node:child_process';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const digest = (bytes) => createHash('sha256').update(bytes).digest('hex');

// A missing registry archive needs its package identity, expected digest and restore steps in the final diagnostic:
// `HTTP 404` alone does not say what is missing or how to put it back. Restore steps chain with `&&` so a failed
// download or a digest mismatch cannot still upload bytes to the pinned path.
function unavailable(tool, url, { status, digest: actual } = {}) {
  const lines = [`ERROR: build tool package unavailable: ${tool.archive}`, `  URL: ${url}`,
    `  Expected SHA-256: ${tool.sha256}`];
  if (status) lines.push(`  HTTP status: ${status}`);
  if (actual) lines.push(`  Served SHA-256: ${actual}`, '  Different bytes for the same pin; the job\'s own checksum ' +
    'check rejects them. Restore the pinned file, never use this one.');
  if (tool.upstream) {
    lines.push('  Restore it, then retry this job:',
      `    curl -fL -o /tmp/${tool.archive} '${tool.upstream}' &&`,
      `    echo '${tool.sha256}  /tmp/${tool.archive}' | sha256sum -c - &&`,
      `    curl -f --header "JOB-TOKEN:$CI_JOB_TOKEN" --upload-file /tmp/${tool.archive} '${url}'`);
  } else {
    lines.push(`  Restore the pinned ${tool.archive} (SHA-256 ${tool.sha256}) and upload it to:`, `    ${url}`);
  }
  lines.push('  The daily patrol check lists every pin and its state: GET /build/packages');
  return lines.join('\n');
}

async function fetchArchiveWithCurl(url, { signal }) {
  const { stdout } = await promisify(execFile)('curl', [
    '--fail', '--location', '--silent', '--show-error', '--max-time', '180', url,
  ], { signal, encoding: 'buffer', maxBuffer: 128 * 1024 * 1024 });
  return new Response(stdout);
}

export async function prepareArchive(tool, root, fetchArchive = fetchArchiveWithCurl) {
  const path = join(root, tool.cacheDirectory, `${tool.sha256}-${tool.archive}`);
  const cached = await readFile(path).catch((error) => {
    if (error.code !== 'ENOENT') throw error;
  });
  if (cached && digest(cached) === tool.sha256) return path;

  for (let attempt = 1; attempt <= 3; attempt++) {
    let served = null;
    try {
      const response = await fetchArchive(tool.url, { signal: AbortSignal.timeout(180_000) });
      if (!response.ok) {
        served = { status: response.status };
        throw new Error(`HTTP ${response.status}`);
      }
      const bytes = Buffer.from(await response.arrayBuffer());
      const actual = digest(bytes);
      if (actual !== tool.sha256) {
        served = { digest: actual };
        throw new Error('archive checksum mismatch');
      }
      await mkdir(dirname(path), { recursive: true });
      await writeFile(path, bytes);
      return path;
    } catch (error) {
      console.error(`${tool.archive}, attempt ${attempt}: ${error.message}`);
      if (attempt === 3) {
        // The last attempt says what the job needs to act on, not only the HTTP status it happened to get.
        console.error(unavailable(tool, tool.url, served ?? {}));
        throw error;
      }
      await delay(2000);
    }
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const tools = JSON.parse(await readFile(new URL('./windows-test-tools.json', import.meta.url), 'utf8'));
  tools.python = JSON.parse(await readFile(new URL('./windows-build-python.json', import.meta.url), 'utf8'));
  const runtime = JSON.parse(await readFile(new URL('./git-runtime-lock.json', import.meta.url), 'utf8'));
  for (const [name, pin] of Object.entries({ git: runtime.windows, bundledLfs: runtime.lfs['windows-amd64'] })) {
    tools[name] = { ...pin, archive: pin.url.split('/').at(-1), cacheDirectory: '.cache/test-lfs' };
  }
  tools.git.mirrorPackage = 'git-runtime-archives';
  const root = resolve(process.argv[2] || '.');
  const requested = process.argv[3];
  if (requested && !tools[requested]) throw new Error(`Unknown Windows tool: ${requested}`);
  const selected = requested ? [tools[requested]] : [...new Map(Object.values(tools).map(tool => [tool.sha256, tool])).values()];
  const mirror = process.env.CI_JOB_TOKEN && process.env.CI_API_V4_URL && process.env.CI_PROJECT_ID
    ? `${process.env.CI_API_V4_URL}/projects/${process.env.CI_PROJECT_ID}/packages/generic`
    : null;
  await Promise.all(selected.map(async (tool) => {
    // `upstream` is where a person restores this file from when the registry no longer serves it (ISR-406); the
    // download itself keeps preferring the registry, which is fast from the runners.
    const source = mirror
      ? { ...tool, upstream: tool.url, url: `${mirror}/${tool.mirrorPackage ?? 'windows-ci-tools'}/${tool.sha256}/${tool.archive}` }
      : tool;
    const download = mirror
      ? (url, options) => fetch(url, { ...options, headers: { 'JOB-TOKEN': process.env.CI_JOB_TOKEN } })
      : fetchArchiveWithCurl;
    console.log(`Verified ${await prepareArchive(source, root, download)}`);
  }));
}
