#!/usr/bin/env node
// Extract the WebUI module script from the single-file HTML and parse it with
// Node. This catches syntax errors without needing a browser or a WebView.
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const html = readFileSync(new URL('../webroot/index.html', import.meta.url), 'utf8');
const match = html.match(/<script type="module">([\s\S]*?)<\/script>/);
if (!match) {
    console.error('WebUI module script not found in webroot/index.html');
    process.exit(1);
}

const directory = mkdtempSync(join(tmpdir(), 'wct-webui-'));
const script = join(directory, 'webui.mjs');
try {
    writeFileSync(script, match[1]);
    const result = spawnSync(process.execPath, ['--check', script], { stdio: 'inherit' });
    if (result.error) {
        console.error(result.error.message);
        process.exit(1);
    }
    if (result.status !== 0) process.exit(result.status ?? 1);
} finally {
    rmSync(directory, { recursive: true, force: true });
}

console.log('WebUI JavaScript syntax OK');
