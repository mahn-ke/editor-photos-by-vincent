// Shared helpers of the black-box parity harness (see run.mjs for usage).
// Everything here talks to the server under test over HTTP or reads/writes its SQLite file;
// nothing imports the app's own modules. The fake Immich (fake-immich.js) is a test-only fixture.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createDecipheriv, createHash, hkdfSync, randomUUID } from 'node:crypto';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import http from 'node:http';
import { createRequire } from 'node:module';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { fileURLToPath, pathToFileURL } from 'node:url';

export { assert, randomUUID };
export const HERE = path.dirname(fileURLToPath(import.meta.url));
export const ROOT = path.resolve(HERE, '../../..');
export const APP_DIR = path.join(ROOT, 'app');
export const DEFAULT_RUST_BIN = path.join(ROOT, 'app/rust/target/release/editor-photos');
// The JS server was removed from this repository; to run it (e.g. to record new goldens) point
// EP_JS_APP or --js-app at the app/ of a checkout of commit f94bfff (npm ci there first)
export const jsApp = { dir: process.env.EP_JS_APP ? path.resolve(process.env.EP_JS_APP) : null };

const require = createRequire(path.join(APP_DIR, 'package.json'));
export const sharp = (await import(pathToFileURL(require.resolve('sharp')).href)).default;
const fakeModule = await import(pathToFileURL(path.join(HERE, 'fake-immich.js')).href);
export const { FAKE_USER, generateLibrary } = fakeModule;

export const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
export const sha256hex = value => createHash('sha256').update(value).digest('hex');

export async function waitFor(fn, { timeout = 45000, interval = 100, message = 'condition' } = {}) {
    const end = Date.now() + timeout;
    let last;
    for (;;) {
        try {
            last = await fn();
            if (last) return last;
        } catch (error) {
            last = error;
        }
        if (Date.now() > end) throw new Error(`Timed out waiting for ${message}${last instanceof Error ? `: ${last.message}` : ''}`);
        await sleep(interval);
    }
}

export async function freePort() {
    const server = net.createServer();
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    const { port } = server.address();
    await new Promise(resolve => server.close(resolve));
    return port;
}

// ---- Fake Immich (fake-immich.js) behind a small proxy ----
// The proxy can override the thumbnail/preview of chosen assets (synthetic photos with a
// matching preview, so masks and suggestions see the same picture as the renderer).
export async function startImmich(options = {}) {
    const fake = await fakeModule.startFakeImmich(options);
    const inner = new URL(fake.url);
    const overrides = new Map(); // assetId → { preview: { bytes, type }, thumbnail?: { bytes, type } }
    const authed = (req) => {
        const bearer = /^Bearer (.+)$/.exec(req.headers.authorization || '')?.[1];
        const key = req.headers['x-api-key'];
        return (bearer && fake.tokens.has(bearer)) || (key && [...fake.apiKeys.values()].some(k => k.secret === key));
    };
    const proxy = http.createServer((req, res) => {
        const m = /^\/api\/assets\/([^/?]+)\/thumbnail(\?|$)/.exec(req.url);
        if (m && req.method === 'GET' && overrides.has(m[1]) && fake.assets.has(m[1])) {
            fake.requests.push({ method: req.method, path: `/api/assets/${m[1]}/thumbnail`, query: Object.fromEntries(new URL(req.url, 'http://x').searchParams), headers: req.headers, body: null });
            if (!authed(req)) {
                res.writeHead(401, { 'content-type': 'application/json' });
                return res.end('{"message":"Invalid user token"}');
            }
            const size = new URL(req.url, 'http://x').searchParams.get('size') || 'thumbnail';
            const o = overrides.get(m[1]);
            const { bytes, type } = o[size] ?? o.preview;
            res.writeHead(200, { 'content-type': type, 'content-length': bytes.length, etag: `"ov-${m[1]}-${size}"` });
            return res.end(bytes);
        }
        const upstream = http.request({ host: inner.hostname, port: inner.port, path: req.url, method: req.method, headers: req.headers }, (r) => {
            res.writeHead(r.statusCode, r.headers);
            r.pipe(res);
        });
        upstream.on('error', () => {
            if (!res.headersSent) res.writeHead(502);
            res.end();
        });
        req.pipe(upstream);
    });
    await new Promise(resolve => proxy.listen(0, '127.0.0.1', resolve));
    const closeInner = fake.close;
    return Object.assign(fake, {
        innerUrl: fake.url,
        url: `http://127.0.0.1:${proxy.address().port}`,
        overrides,
        close: async () => {
            proxy.closeAllConnections?.();
            await new Promise(resolve => proxy.close(resolve));
            await closeInner();
        },
    });
}

// A photo of the user's library (fileCreatedAt without zone, like the fake's own assets)
export function addAsset(fake, { name, takenAt = new Date().toISOString(), createdAt, id = randomUUID(), ...extra } = {}) {
    fake.assets.set(id, {
        id, ratio: 1.33, isImage: true, fileCreatedAt: takenAt.replace(/Z$/, ''), localOffsetHours: 0, duration: null, stack: null,
        originalFileName: name ?? `IMG_${id.slice(0, 8)}.jpg`, ...(createdAt ? { createdAt } : {}), ...extra,
    });
    return fake.assets.get(id);
}

// Deterministic synthetic photo: gradients, a horizon, a disc and fine texture
export function syntheticPixels(width, height, seed = 1) {
    const data = Buffer.alloc(width * height * 3);
    let s = seed >>> 0;
    const rnd = () => ((s = (Math.imul(s, 1664525) + 1013904223) >>> 0) / 2 ** 32);
    const horizon = 0.55 * height;
    for (let y = 0; y < height; y++) {
        for (let x = 0; x < width; x++) {
            const u = x / width, v = y / height;
            let r, g, b;
            if (y + (x - width / 2) * 0.03 < horizon) { // a slightly tilted sky
                r = 60 + 80 * v; g = 110 + 70 * v; b = 200 - 20 * v;
            } else {
                r = 70 + 60 * u; g = 90 + 50 * (1 - v); b = 40 + 30 * u;
            }
            const dx = (u - 0.62) * width, dy = (v - 0.4) * height, rad = 0.12 * Math.min(width, height);
            if (dx * dx + dy * dy < rad * rad) { r = 235; g = 190; b = 120; }
            const t = (((x >> 3) ^ (y >> 3)) & 1) * 10 + (rnd() - 0.5) * 12;
            const j = (y * width + x) * 3;
            data[j] = Math.max(0, Math.min(255, Math.round(r + t)));
            data[j + 1] = Math.max(0, Math.min(255, Math.round(g + t)));
            data[j + 2] = Math.max(0, Math.min(255, Math.round(b + t)));
        }
    }
    return data;
}

// Registers a synthetic JPEG as an asset's original (and its preview, through the proxy)
export async function addSyntheticPhoto(fake, { width = 1600, height = 1200, seed = 1, name, takenAt, createdAt } = {}) {
    const raw = syntheticPixels(width, height, seed);
    const bytes = await sharp(raw, { raw: { width, height, channels: 3 } }).jpeg({ quality: 95 }).toBuffer();
    const asset = addAsset(fake, { name: name ?? `SYN_${seed}.jpg`, takenAt, createdAt, ratio: width / height });
    fake.uploads.set(asset.id, bytes);
    const scale = Math.min(1, 1440 / Math.max(width, height));
    const preview = await sharp(raw, { raw: { width, height, channels: 3 } }).resize(Math.round(width * scale), Math.round(height * scale)).jpeg({ quality: 90 }).toBuffer();
    const thumb = await sharp(raw, { raw: { width, height, channels: 3 } }).resize({ height: 250 }).jpeg({ quality: 80 }).toBuffer();
    fake.overrides.set(asset.id, { preview: { bytes: preview, type: 'image/jpeg' }, thumbnail: { bytes: thumb, type: 'image/jpeg' } });
    return asset;
}

// ---- Fake Gotify ----
export async function startGotify() {
    const sent = [];
    const server = http.createServer((req, res) => {
        let body = '';
        req.on('data', (chunk) => { body += chunk; });
        req.on('end', () => {
            try {
                sent.push({ key: req.headers['x-gotify-key'], url: req.url, body: JSON.parse(body) });
            } catch {
                sent.push({ key: req.headers['x-gotify-key'], url: req.url, body });
            }
            res.writeHead(200, { 'content-type': 'application/json' }).end('{}');
        });
    });
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    return { sent, url: `http://127.0.0.1:${server.address().port}`, close: () => new Promise(resolve => server.close(resolve)) };
}

// ---- The server under test, as a child process configured only through env vars ----
export async function startServer(kind, { env = {}, rustBin = DEFAULT_RUST_BIN, port, quiet = true } = {}) {
    port ??= await freePort();
    const local = `http://127.0.0.1:${port}`;
    const fullEnv = {
        PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: process.env.TMPDIR ?? os.tmpdir(),
        PORT: String(port), APP_BASE_URL: local, ...env,
    };
    for (const [k, v] of Object.entries(fullEnv)) if (v === undefined || v === null) delete fullEnv[k];
    if (kind === 'rust' && !existsSync(rustBin)) throw new Error(`Rust server binary not found at ${rustBin} (build it with cargo build --release in app/rust)`);
    if (kind === 'js' && !(jsApp.dir && existsSync(path.join(jsApp.dir, 'main.js')))) throw new Error('The JS server is not in this repository any more: pass --js-app <checkout of f94bfff>/app (or EP_JS_APP)');
    const [cmd, args, cwd] = kind === 'js' ? [process.execPath, ['main.js'], jsApp.dir] : [rustBin, [], path.dirname(rustBin)];
    const child = spawn(cmd, args, { cwd, env: fullEnv, stdio: ['ignore', 'pipe', 'pipe'] });
    const log = [];
    const collect = chunk => { for (const line of String(chunk).split('\n')) if (line) log.push(line); if (log.length > 2000) log.splice(0, log.length - 2000); };
    child.stdout.on('data', collect);
    child.stderr.on('data', collect);
    let exited = null;
    const exit = new Promise(resolve => child.on('exit', (code, signal) => { exited = { code, signal }; resolve(exited); }));
    await waitFor(async () => {
        if (exited) throw new Error(`${kind} server exited (${JSON.stringify(exited)}):\n${log.slice(-30).join('\n')}`);
        const res = await fetch(`${local}/healthz`);
        return res.ok;
    }, { timeout: 60000, interval: 100, message: `${kind} server /healthz` }).catch((error) => {
        child.kill('SIGKILL');
        throw new Error(`${error.message}\n--- server log ---\n${log.slice(-30).join('\n')}`);
    });
    return {
        kind, port, local, pid: child.pid, child, log,
        publicBase: fullEnv.APP_BASE_URL.replace(/\/+$/, ''),
        dataDir: fullEnv.DATA_DIR,
        async stop() {
            if (exited) return exited;
            child.kill('SIGTERM');
            const timer = setTimeout(() => child.kill('SIGKILL'), 8000);
            const result = await exit;
            clearTimeout(timer);
            return result;
        },
        printLog: () => { if (!quiet) console.log(log.join('\n')); return log.join('\n'); },
    };
}

export function tempDir(prefix) {
    return mkdtempSync(path.join(os.tmpdir(), `ep-parity-${prefix}-`));
}
export const removeDir = dir => rmSync(dir, { recursive: true, force: true });

// The server's SQLite file (WAL mode, shared with the running server)
export function openDb(dataDir) {
    const db = new DatabaseSync(path.join(dataDir, 'sessions.sqlite'));
    db.exec('PRAGMA busy_timeout = 10000');
    return db;
}

// Decrypts a stored session token with the cookie, as the session store must (byte format check)
export function decryptSessionToken(cookie, blob) {
    const key = Buffer.from(hkdfSync('sha256', Buffer.from(cookie, 'base64url'), Buffer.alloc(0), 'editor-photos immich token', 32));
    const data = Buffer.from(blob);
    const decipher = createDecipheriv('aes-256-gcm', key, data.subarray(0, 12));
    decipher.setAuthTag(data.subarray(12, 28));
    return Buffer.concat([decipher.update(data.subarray(28)), decipher.final()]).toString('utf8');
}

// ---- Cookie-jar browser (like test/helpers.js), aware of a public base URL ----
// ---- Golden recording: what a scenario saw over HTTP, normalised so two runs compare ----
export const recorder = { on: false, entries: [], pending: [] };
export function normalise(text) {
    return String(text)
        .replace(/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi, '<uuid>')
        .replace(/https?:\/\/(127\.0\.0\.1|localhost):\d+/g, '<host>')
        .replace(/\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})?/g, '<ts>')
        .replace(/[A-Za-z0-9_-]{20,}/g, '<tok>')
        .replace(/\b[0-9a-f]{12,}\b/g, '<hex>')
        .replace(/\b\d{10,}\b/g, '<n>');
}
// The JSON's shape: key order and value types (values vary between runs: ids, times, scores)
export function shape(v) {
    if (v === null) return null;
    if (Array.isArray(v)) return v.length ? [shape(v[0])] : [];
    if (typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, shape(x)]));
    return typeof v;
}
async function recordResponse(method, target, response) {
    const ct = (response.headers.get('content-type') || '').toLowerCase();
    let body = null;
    if (ct.startsWith('application/json')) {
        const text = await response.clone().text();
        try { body = shape(JSON.parse(text)); } catch { body = 'invalid-json'; }
    } else if (ct.startsWith('text/html')) {
        body = `html:${sha256hex(normalise(await response.clone().text())).slice(0, 16)}`;
    } else if (ct.startsWith('text/')) {
        body = normalise(await response.clone().text()).slice(0, 200);
    }
    const url = new URL(target, 'http://x');
    recorder.entries.push({
        req: `${method} ${normalise(url.pathname + url.search)}`,
        status: response.status,
        type: ct || null,
        cache: response.headers.get('cache-control'),
        location: response.headers.get('location') && normalise(response.headers.get('location')),
        cookies: response.headers.getSetCookie().map(c => normalise(c.replace(/=[^;]*/, '=<v>').replace(/Expires=[^;]*/i, 'Expires=<date>'))),
        body,
    });
}
// Consecutive identical requests (polling a job, waiting for the background) collapse to the last
export function recorded() {
    const out = [];
    for (const e of recorder.entries) {
        if (out.length && out.at(-1).req === e.req) out[out.length - 1] = e;
        else out.push(e);
    }
    return out;
}
// Immich calls made with the user's session token. Background calls use the API key, and the
// background setup after sign-in (API keys, workflow) runs asynchronously, so both depend on timing
// and are checked by the background/enroll scenarios instead.
export function upstreamCalls(fake) {
    const counts = {};
    for (const r of fake.requests.filter(r => /^Bearer /.test(r.headers.authorization || '') && !/^\/api\/(api-keys|workflows)\b/.test(r.path))) {
        const key = `${r.method} ${normalise(r.path)}`;
        counts[key] = (counts[key] ?? 0) + 1;
    }
    return Object.fromEntries(Object.entries(counts).sort(([a], [b]) => a.localeCompare(b)));
}

export class Browser {
    constructor(server) {
        this.local = server.local;
        this.public = server.publicBase;
        this.cookies = new Map();
    }

    toLocal(target) {
        if (target.startsWith(this.public)) return this.local + target.slice(this.public.length);
        if (/^https?:\/\//.test(target)) return target;
        return this.local + target;
    }

    cookieHeader() {
        return [...this.cookies].map(([name, value]) => `${name}=${value}`).join('; ');
    }

    // `json`: request body as JSON; `origin`: false to send none (writes get the app's origin)
    async request(target, { method = 'GET', headers = {}, body, json, origin } = {}) {
        const h = { ...headers };
        const cookie = this.cookieHeader();
        if (cookie && !h.cookie) h.cookie = cookie;
        if (json !== undefined) {
            h['content-type'] = 'application/json';
            body = JSON.stringify(json);
        }
        if (!['GET', 'HEAD'].includes(method) && origin !== false && !('origin' in h)) h.origin = origin ?? this.public;
        const response = await fetch(this.toLocal(target), { method, redirect: 'manual', headers: h, body });
        if (recorder.on && !/^https?:\/\//.test(target.replace(this.public, ''))) await recordResponse(method, target.startsWith(this.public) ? target.slice(this.public.length) : target, response);
        for (const header of response.headers.getSetCookie()) {
            const [pair, ...attributes] = header.split(';');
            const name = pair.slice(0, pair.indexOf('=')).trim();
            const value = pair.slice(pair.indexOf('=') + 1).trim();
            const expired = attributes.some(a => /^\s*expires=Thu, 01 Jan 1970/i.test(a)) || attributes.some(a => /^\s*max-age=0\s*$/i.test(a));
            if (expired || !value) this.cookies.delete(name);
            else this.cookies.set(name, value);
        }
        return response;
    }

    async json(target, options = {}) {
        const response = await this.request(target, options);
        const text = await response.text();
        let body;
        try { body = text ? JSON.parse(text) : null; } catch { body = text; }
        return { status: response.status, headers: response.headers, body };
    }

    async post(target, json = {}, options = {}) {
        return this.json(target, { ...options, method: 'POST', json });
    }

    // App → (fake) Immich authorize → app callback; the fake's redirect URI is the public base
    async signIn(returnTo = '/', headers = {}) {
        const login = await this.request(`/auth/login?return=${encodeURIComponent(returnTo)}`);
        const location = login.headers.get('location');
        if (!location) throw new Error(`sign-in: /auth/login answered ${login.status} without a location`);
        const callback = await this.request(location, { headers });
        return { login, callback };
    }

    // Starts a save and polls its job until it ends
    async save(assetId, body, { timeout = 120000 } = {}) {
        const started = await this.post(`/api/edit/${assetId}/save`, body);
        if (started.status !== 202) throw new Error(`save answered ${started.status}: ${JSON.stringify(started.body)}`);
        return this.waitJob(started.body.jobId, { timeout });
    }

    async waitJob(jobId, { timeout = 120000 } = {}) {
        return waitFor(async () => {
            const job = await this.json(`/api/jobs/${jobId}`);
            if (job.status !== 200) throw new Error(`job answered ${job.status}`);
            return job.body.status === 'done' || job.body.status === 'error' ? job.body : null;
        }, { timeout, interval: 50, message: `job ${jobId}` });
    }
}

// ---- Small utilities ----
export const lastRequest = (fake, p, filter = () => true) => fake.requests.findLast(r => r.path === p && filter(r));
export const withBearer = r => /^Bearer /.test(r.headers.authorization || '');
export const editsOf = (fake, id) => fake.metadata.get(id)?.get('editor-photos')?.edits ?? [];
export const libraryImages = fake => [...fake.assets.values()].filter(a => a.isImage);

// FNV-1a 32 of a string (bench checksums)
export function fnv1a(text) {
    let h = 0x811c9dc5;
    for (const byte of Buffer.from(text)) {
        h ^= byte;
        h = Math.imul(h, 0x01000193) >>> 0;
    }
    return h.toString(16).padStart(8, '0');
}

// A user's background jobs and state, for waiting on background work
export const bgUser = (db, userId = FAKE_USER.id) => db.prepare('SELECT * FROM bg_users WHERE user_id = ?').get(userId);
export const bgJobs = (db, userId = FAKE_USER.id) => db.prepare('SELECT * FROM bg_jobs WHERE user_id = ?').all(userId);

// Waits until the background job queue has nothing due soon (sign-in work done)
export async function waitBackgroundIdle(db, { timeout = 60000, userId = FAKE_USER.id } = {}) {
    await waitFor(() => {
        const soon = Date.now() + 10000;
        const busy = db.prepare("SELECT COUNT(*) AS n FROM bg_jobs WHERE user_id = ? AND run_after <= ? AND kind != 'poll'").get(userId, soon).n;
        const user = bgUser(db, userId);
        return busy === 0 && (!user || !user.enabled || user.last_poll);
    }, { timeout, interval: 200, message: 'background queue to settle' });
    await sleep(300);
}
