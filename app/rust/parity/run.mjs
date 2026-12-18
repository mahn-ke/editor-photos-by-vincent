#!/usr/bin/env node
// Black-box HTTP scenarios of editor-photos: the scenarios of the former JS test suite
// (app/test/*.test.js, removed with the JS server at commit f94bfff), run against the server as a
// child process configured only through env vars (PORT, APP_BASE_URL, IMMICH_BASE_URL, DATA_DIR,
// CACHE_DIR, MODEL_DIR, GOTIFY_URL, GOTIFY_TOKEN, RAW_EDITS, APP_SECRET), with a fake Immich
// (fake-immich.js, test-only, in this process behind a small proxy) and a fake Gotify. Scenarios
// drive the HTTP routes and look at the fake's state and the server's SQLite file.
//
// Usage (from app/, after `npm ci`; the Rust binary from `cargo build --release` in app/rust):
//   node rust/parity/run.mjs --server rust --golden     # also compare every scenario with the JS goldens
//                                                       # (same as: cargo test --release --test parity -- --ignored)
//   node rust/parity/run.mjs --server rust [--bin path/to/editor-photos] [--only <regex>]
//   The JS server is not in this repository any more; with a checkout of f94bfff (npm ci in its app/):
//   node rust/parity/run.mjs --server js --js-app <checkout>/app --record   # re-record golden/
//   node rust/parity/run.mjs --server both --js-app <checkout>/app          # side by side, cross-checks
//   --models <dir>  ONNX models (clip-vision, depth, matte, sky, face .onnx); default $PARITY_MODEL_DIR.
//                   Suites that need them are skipped without (the servers would download ~330 MB).
//   --verbose       print the server log of failing suites
//
// Goldens (golden/js-f94bfff.json): per scenario the JS server's responses (status, content type,
// Cache-Control, Location, cookie attributes, JSON shape, HTML hash; repeated polls collapsed) and
// its Immich calls with the user's token; golden/render-js, masks-js, suggest-js.json: the reference
// renders, masks and suggestion outcomes compared by suites/render.mjs.
//
// Mapping of the original tests (app/test/*.test.js) → suites here. "exact" = the same
// assertions through HTTP; "approx" = the closest black-box equivalent (seeded DB rows instead of
// stub graders/fake clocks, property-based checks where the real CLIP grader decides); "unit" =
// pure-function tests with no HTTP surface, covered by `cargo test` in app/rust instead.
//   server.test.js     → suites/server.mjs      all exact (fake-request checks filtered to user-token requests, since background work runs too)
//   sessions.test.js   → suites/server.mjs      'session …' scenarios: storage format/encryption, tampering, row swap, idle expiry exact;
//                                                login-state 10-minute expiry not observable (in memory) → covered by the state-reuse scenario only
//   edits.test.js      → suites/edits.mjs       exact, except: "jobs are private" approx (only one fake user); "apply and trash the rest of the
//                                                subject" approx (through POST /api/suggestions/:id/apply with a seeded suggestion instead of editor.save);
//                                                "apply keeps a well-matched RAW" not portable (needs a stub rawService / a real DNG) → reported as skipped
//   enroll.test.js     → suites/enroll.mjs      approx (sign in, drop the bg_users row, next request re-enrols; /background/stop then a request does not)
//   background.test.js → suites/background.mjs  approx (https base so webhooks exist; real background scheduler instead of runOnce/clock);
//                                                "pair keys recognise Pixel RAW naming" = unit
//   cleanup.test.js    → suites/cleanup.mjs     approx (candidates seeded instead of a no-improvement stub grader; announcer driven by
//                                                /api/background/check + seeded timestamps instead of a fake clock); dismissAndTrash and sweep exact semantics
//   subjects.test.js   → suites/subjects.mjs    approx (partner-owned photo not representable in the fake; RAW-keeping variant needs RAW_EDITS + a DNG)
//   suggest.test.js    → suites/suggest.mjs     approx (real CLIP grader: property-based outcome checks; tweak/edited/raw-half exact)
//   (new)              → suites/masks.mjs       Tools masks with the real models, save with tools
//   (new)              → suites/render.mjs      render accuracy: JPEGs of both servers compared (PSNR, CIEDE2000, EXIF, ICC) in --server both
//   (new, both only)   → compat (below)         a session and background key created by one server keep working on the other (same DATA_DIR)
//   immich/learn/edit-core/horizon/layout/raw-develop.test.js = unit (no HTTP surface)

import { cpSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import {
    Browser, DEFAULT_RUST_BIN, FAKE_USER, HERE, assert, generateLibrary, openDb, removeDir, startGotify, startImmich, startServer,
    tempDir, waitBackgroundIdle, waitFor, bgUser, jsApp, recorded, recorder, upstreamCalls,
} from './lib.mjs';
import { compareRenders } from './suites/render.mjs';

const SUITES = ['server', 'edits', 'enroll', 'background', 'cleanup', 'notifyoff', 'subjects', 'suggest', 'masks', 'render'];
const MODEL_FILES = ['clip-vision.onnx', 'depth.onnx', 'face.onnx', 'matte.onnx', 'sky.onnx'];

function parseArgs(argv) {
    const args = { server: 'js', only: null, bin: process.env.RUST_BIN || DEFAULT_RUST_BIN, models: process.env.PARITY_MODEL_DIR || null, verbose: false };
    for (let i = 0; i < argv.length; i++) {
        const a = argv[i];
        if (a === '--server') args.server = argv[++i];
        else if (a === '--only') args.only = new RegExp(argv[++i], 'i');
        else if (a === '--bin') args.bin = path.resolve(argv[++i]);
        else if (a === '--models') args.models = path.resolve(argv[++i]);
        else if (a === '--verbose') args.verbose = true;
        else if (a === '--js-app') jsApp.dir = path.resolve(argv[++i]);
        else if (a === '--record') args.record = true;
        else if (a === '--golden') args.golden = true;
        else throw new Error(`Unknown argument ${a}`);
    }
    if (!['js', 'rust', 'both'].includes(args.server)) throw new Error('--server js|rust|both');
    return args;
}

// ---- Goldens: what the JS server (commit f94bfff) answered in each scenario ----
const GOLDEN_FILE = path.join(HERE, 'golden', 'js-f94bfff.json');
const observed = {};
const golden = existsSync(GOLDEN_FILE) ? JSON.parse(readFileSync(GOLDEN_FILE, 'utf8')) : { scenarios: {} };
function goldenDiff(expected, seen) {
    if (!expected) return 'no golden recorded for this scenario';
    const a = expected.responses, b = seen.responses;
    for (let i = 0; i < Math.max(a.length, b.length); i++) {
        if (JSON.stringify(a[i]) !== JSON.stringify(b[i])) return `response ${i + 1}: JS ${JSON.stringify(a[i])} | Rust ${JSON.stringify(b[i])}`;
    }
    const keys = [...new Set([...Object.keys(expected.upstream), ...Object.keys(seen.upstream)])];
    const differs = keys.filter(k => expected.upstream[k] !== seen.upstream[k]).map(k => `${k}: JS ${expected.upstream[k] ?? 0} | Rust ${seen.upstream[k] ?? 0}`);
    return differs.length ? `Immich calls ${differs.join('; ')}` : null;
}

const haveModels = dir => Boolean(dir) && MODEL_FILES.every(f => existsSync(path.join(dir, f)));

// One suite against one server: fresh fake Immich, Gotify, data and cache dirs
async function runSuite(kind, suite, args) {
    const results = [];
    const selected = suite.scenarios.filter(s => !args.only || args.only.test(suite.name) || args.only.test(s.name));
    if (!selected.length) return results;
    if (suite.needsModels && !haveModels(args.models)) {
        for (const s of selected) results.push({ suite: suite.name, name: s.name, maps: s.maps, status: 'SKIP', error: 'no --models dir' });
        return results;
    }
    const library = suite.library ? suite.library() : generateLibrary({ months: 3, now: new Date(Date.now() - 40 * 24 * 3600e3) });
    const fake = await startImmich({ library });
    const gotify = await startGotify();
    const dataDir = tempDir(`${kind}-${suite.name}-data`);
    const cacheDir = tempDir(`${kind}-${suite.name}-cache`);
    const modelDir = args.models && haveModels(args.models) ? args.models : path.join(cacheDir, 'models');
    const env = {
        IMMICH_BASE_URL: fake.url, DATA_DIR: dataDir, CACHE_DIR: cacheDir, MODEL_DIR: modelDir,
        GOTIFY_URL: gotify.url, GOTIFY_TOKEN: suite.gotifyToken ?? '', ...(suite.env ?? {}),
    };
    const ctx = {
        kind, fake, gotify, dataDir, cacheDir, env, args, state: {}, user: FAKE_USER,
        server: null,
        browser: () => new Browser(ctx.server),
        get db() {
            ctx._db ??= openDb(dataDir);
            return ctx._db;
        },
        async start(extraEnv = {}) {
            // https suites listen on localhost but believe they are https://editor.test (webhooks are https-only)
            const base = suite.https ? { APP_BASE_URL: 'https://editor.test' } : {};
            ctx.server = await startServer(kind, { env: { ...env, ...base, ...extraEnv }, rustBin: args.bin, port: ctx.port });
            ctx.port = ctx.server.port;
            return ctx.server;
        },
        async restart(extraEnv = {}) {
            ctx._db?.close();
            ctx._db = null;
            await ctx.server.stop();
            return ctx.start(extraEnv);
        },
        signedIn: async () => {
            const b = ctx.browser();
            await b.signIn();
            if (!b.cookies.has('ep_session')) throw new Error('sign-in failed');
            // The background setup runs after the redirect; wait until it left its row
            await waitFor(() => bgUser(ctx.db), { message: 'background setup after sign-in' });
            return b;
        },
        idle: () => waitBackgroundIdle(ctx.db),
        // Writes to the server's database only while its background queue is idle: the JS server
        // has no busy timeout and crashes on SQLITE_BUSY when a write of ours overlaps one of its own
        async write(sql, ...params) {
            await waitBackgroundIdle(ctx.db);
            return ctx.db.prepare(sql).run(...params);
        },
    };
    try {
        await ctx.start();
        if (suite.before) await suite.before(ctx);
        for (const s of selected) {
            fake.requests.length = 0;
            recorder.on = Boolean(args.record || args.golden);
            recorder.entries = [];
            const started = Date.now();
            try {
                if (s.skip) {
                    results.push({ suite: suite.name, name: s.name, maps: s.maps, status: 'SKIP', error: s.skip });
                    continue;
                }
                await s.run(ctx);
                const seen = { responses: recorded(), upstream: upstreamCalls(fake) };
                const key = `${suite.name}: ${s.name}`;
                observed[key] = seen;
                const diff = args.golden ? goldenDiff(golden.scenarios?.[key], seen) : null;
                if (diff) throw new Error(`differs from the JS golden: ${diff}`);
                results.push({ suite: suite.name, name: s.name, maps: s.maps, status: 'PASS', ms: Date.now() - started });
            } catch (error) {
                results.push({ suite: suite.name, name: s.name, maps: s.maps, status: 'FAIL', error: error.stack?.split('\n').slice(0, 4).join(' | ') ?? String(error), ms: Date.now() - started });
                if (args.verbose) console.log(ctx.server?.log.slice(-40).join('\n'));
            }
        }
    } catch (error) {
        for (const s of selected) if (!results.some(r => r.name === s.name)) results.push({ suite: suite.name, name: s.name, maps: s.maps, status: 'FAIL', error: `suite setup: ${error.message}` });
    } finally {
        ctx._db?.close();
        await ctx.server?.stop().catch(() => {});
        await fake.close();
        await gotify.close();
        removeDir(dataDir);
        removeDir(cacheDir);
    }
    return results;
}

// A session (and the background key sealed with the master key) made by one server is used by the
// other on the same DATA_DIR: the formats must be byte-compatible
async function runCompat(args, from, to) {
    const name = `session + background key made by ${from} work on ${to}`;
    const fake = await startImmich({ library: generateLibrary({ months: 1, now: new Date(Date.now() - 40 * 24 * 3600e3) }) });
    const dataDir = tempDir('compat-data');
    const cacheDir = tempDir('compat-cache');
    const env = { IMMICH_BASE_URL: fake.url, DATA_DIR: dataDir, CACHE_DIR: cacheDir, MODEL_DIR: args.models ?? path.join(cacheDir, 'models') };
    let server;
    try {
        server = await startServer(from, { env, rustBin: args.bin });
        const browser = new Browser(server);
        await browser.signIn();
        const db = openDb(dataDir);
        await waitBackgroundIdle(db);
        const key = db.prepare('SELECT api_key_id FROM bg_users WHERE user_id = ?').get(FAKE_USER.id);
        db.close();
        await server.stop();
        server = await startServer(to, { env, rustBin: args.bin, port: server.port });
        const home = await browser.request('/');
        assert.equal(home.status, 200, 'the session cookie still signs in');
        assert.match(await home.text(), /Test User/);
        const status = await browser.json('/api/background');
        assert.equal(status.body.enabled, true);
        fake.requests.length = 0;
        assert.equal((await browser.post('/api/background/check')).status, 200);
        await waitFor(() => fake.requests.some(r => r.path === '/api/search/metadata' && r.headers['x-api-key']), { message: 'a poll with the stored API key' });
        await new Promise(r => setTimeout(r, 500));
        const db2 = openDb(dataDir);
        const row = db2.prepare('SELECT enabled, api_key_id FROM bg_users WHERE user_id = ?').get(FAKE_USER.id);
        db2.close();
        assert.equal(row.enabled, 1, 'the key decrypted (a wrong master-key format would end in a 401 and disable the user)');
        assert.equal(row.api_key_id, key.api_key_id, 'no new key was needed');
        assert.ok(fake.requests.filter(r => r.headers['x-api-key']).every(r => [...fake.apiKeys.values()].some(k => k.secret === r.headers['x-api-key'])));
        return { suite: 'compat', name, maps: 'sessions/background byte compatibility', status: 'PASS' };
    } catch (error) {
        return { suite: 'compat', name, maps: 'sessions/background byte compatibility', status: 'FAIL', error: error.message.split('\n')[0] };
    } finally {
        await server?.stop().catch(() => {});
        await fake.close();
        removeDir(dataDir);
        removeDir(cacheDir);
    }
}

async function runAll(kind, args) {
    const all = [];
    for (const name of SUITES) {
        const suite = (await import(`./suites/${name}.mjs`)).default;
        const results = await runSuite(kind, suite, args);
        for (const r of results) console.log(`${kind.padEnd(4)} ${r.status.padEnd(4)} ${r.suite}: ${r.name}${r.error ? `\n          ${r.error}` : ''}`);
        all.push(...results);
    }
    return all;
}

const summary = (results) => {
    const counted = results.filter(r => r.status !== 'SKIP');
    return { pass: counted.filter(r => r.status === 'PASS').length, total: counted.length, skipped: results.length - counted.length };
};

const args = parseArgs(process.argv.slice(2));
const kinds = args.server === 'both' ? ['js', 'rust'] : [args.server];
const byKind = {};
for (const kind of kinds) byKind[kind] = await runAll(kind, args);

if (args.server === 'both') {
    if (!args.only || args.only.test('compat')) {
        byKind.js.push(await runCompat(args, 'js', 'rust'));
        byKind.rust.push(await runCompat(args, 'rust', 'js'));
    }
    const rows = new Map();
    for (const kind of kinds) for (const r of byKind[kind]) {
        const key = `${r.suite}: ${r.name}`;
        rows.set(key, { ...(rows.get(key) ?? {}), [kind]: r.status });
    }
    console.log(`\n${'scenario'.padEnd(100)} js    rust`);
    for (const [key, v] of rows) console.log(`${key.slice(0, 99).padEnd(100)} ${(v.js ?? '-').padEnd(5)} ${v.rust ?? '-'}`);
    if (!args.only || args.only.test('render')) {
        const comparison = await compareRenders();
        if (comparison) {
            for (const kind of kinds) byKind[kind].push({ suite: 'render', name: 'render accuracy within thresholds', status: comparison.ok ? 'PASS' : 'FAIL', error: comparison.ok ? undefined : 'see results/render-accuracy.json' });
        }
    }
}

if (args.record && kinds.includes('js')) {
    // Freeze the JS behaviour: responses per scenario plus the reference renders, masks and outcomes
    mkdirSync(path.join(HERE, 'golden'), { recursive: true });
    const jsKeys = byKind.js.filter(r => r.status === 'PASS').map(r => `${r.suite}: ${r.name}`);
    writeFileSync(GOLDEN_FILE, JSON.stringify({ commit: 'f94bfff', recordedAt: new Date().toISOString(), scenarios: Object.fromEntries(jsKeys.filter(k => observed[k]).map(k => [k, observed[k]])) }, null, 1));
    for (const dir of ['render-js', 'masks-js']) {
        if (existsSync(path.join(HERE, 'results', dir))) cpSync(path.join(HERE, 'results', dir), path.join(HERE, 'golden', dir), { recursive: true });
    }
    if (existsSync(path.join(HERE, 'results', 'suggest-js.json'))) cpSync(path.join(HERE, 'results', 'suggest-js.json'), path.join(HERE, 'golden', 'suggest-js.json'));
    console.log(`recorded ${jsKeys.length} scenarios to ${GOLDEN_FILE}`);
}
if (args.golden && !kinds.includes('js') && (!args.only || args.only.test('render'))) {
    const comparison = await compareRenders();
    if (comparison) for (const kind of kinds) byKind[kind].push({ suite: 'render', name: 'render accuracy against the JS goldens', status: comparison.ok ? 'PASS' : 'FAIL', error: comparison.ok ? undefined : 'see results/render-accuracy.json' });
}

mkdirSync(path.join(HERE, 'results'), { recursive: true });
let failed = false;
for (const kind of kinds) {
    const s = summary(byKind[kind]);
    console.log(`\n${kind}: ${s.pass}/${s.total} passed${s.skipped ? `, ${s.skipped} skipped` : ''}`);
    if (s.pass !== s.total) failed = true;
    writeFileSync(path.join(HERE, 'results', `parity-${kind}.json`), JSON.stringify({ ...s, results: byKind[kind] }, null, 2));
}
process.exit(failed ? 1 : 0);
