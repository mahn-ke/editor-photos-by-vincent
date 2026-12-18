// background.test.js — with an https base URL (webhooks are only set up for https)
import { FAKE_USER, addAsset, assert, bgUser, randomUUID, sleep, waitFor } from '../lib.mjs';

const KEY_NAME = 'editor.photos background';
const ourKeys = fake => [...fake.apiKeys.values()].filter(k => k.name === KEY_NAME);
const OLD = '2026-03-05T10:00:00.000Z'; // uploaded long ago: not picked up by the poll

export default {
    name: 'background',
    https: true,
    needsModels: true, // recent JPEGs get suggestions computed by the real grader
    scenarios: [
        {
            name: 'sign-in creates a limited API key and the upload webhook, then the backfill stacks existing pairs', maps: 'background.test.js (approx: real scheduler)',
            async run(ctx) {
                const { fake } = ctx;
                const jpeg = addAsset(fake, { name: 'PXL_20260301_101530123.RAW-01.MP.COVER.jpg', takenAt: '2026-03-01T09:15:30.123Z', createdAt: OLD });
                const raw = addAsset(fake, { name: 'PXL_20260301_101530123.RAW-02.ORIGINAL.dng', takenAt: '2026-03-01T09:15:30.123Z', createdAt: OLD });
                const loneRaw = addAsset(fake, { name: 'PXL_20260302_111111111.RAW-02.ORIGINAL.dng', takenAt: '2026-03-02T10:11:11.111Z', createdAt: OLD });
                const b = await ctx.signedIn();
                ctx.state.b = b;
                const s = await waitFor(() => fake.stackOf(jpeg.id), { message: 'pair stacked' });
                const [key] = ourKeys(fake);
                assert.deepEqual([...key.permissions].sort(), ['asset.download', 'asset.read', 'asset.view', 'stack.create', 'stack.read', 'stack.update', 'timeline.read']);
                const row = bgUser(ctx.db);
                assert.ok(row.api_key && !Buffer.from(row.api_key).includes(Buffer.from(key.secret)), 'key stored encrypted');
                assert.equal(Buffer.from(row.api_key).length, 12 + 16 + Buffer.byteLength(key.secret), 'iv ‖ tag ‖ ciphertext');
                assert.equal(row.api_key_id, key.id);
                assert.match(row.webhook_secret, /^[A-Za-z0-9_-]{32}$/);
                const [workflow] = [...fake.workflows.values()];
                assert.equal(workflow.trigger, 'AssetMetadataExtraction');
                assert.equal(workflow.enabled, true);
                assert.equal(workflow.steps[0].method, 'immich-plugin-core#webhook');
                assert.equal(workflow.steps[0].config.url, `https://editor.test/hooks/immich/${FAKE_USER.id}`);
                assert.equal(workflow.steps[0].config.headerName, 'X-Editor-Photos-Secret');
                assert.equal(workflow.steps[0].config.headerValue, row.webhook_secret);
                assert.equal(row.workflow_id, workflow.id);
                assert.equal(s.primaryAssetId, jpeg.id, 'the JPEG stays the shown photo');
                assert.deepEqual([...s.assetIds].sort(), [jpeg.id, raw.id].sort());
                assert.equal(fake.stackOf(loneRaw.id), null, 'a DNG without its JPEG is left alone (for now)');
                const status = await waitFor(async () => { const r = (await b.json('/api/background')).body; return r.rawStacks === 1 && r; }, { message: 'rawStacks 1' });
                assert.equal(status.enabled, true);
                assert.equal(status.webhook, true);
                assert.ok(fake.requests.some(r => r.path === '/api/search/metadata' && r.headers['x-api-key'] === key.secret), 'background work uses the API key');
                const stored = ctx.db.prepare('SELECT * FROM bg_raw_stacks WHERE user_id = ?').all(FAKE_USER.id);
                assert.deepEqual(stored.map(r => [r.jpeg_id, r.raw_id, r.stack_id]), [[jpeg.id, raw.id, s.id]]);
            },
        },
        {
            name: 'a second sign-in reuses the key; a revoked key is replaced', maps: 'background.test.js (approx)',
            async run(ctx) {
                const { fake } = ctx;
                await ctx.idle();
                const [first] = ourKeys(fake);
                await ctx.signedIn();
                await ctx.signedIn();
                await sleep(800);
                await ctx.idle();
                assert.deepEqual(ourKeys(fake).map(k => k.id), [first.id], 'reused: the key lacks user.read, which must not count as revoked');
                assert.equal(fake.workflows.size, 1, 'one webhook');
                fake.apiKeys.clear();
                await ctx.signedIn();
                await waitFor(() => ourKeys(fake).length === 1 && ourKeys(fake)[0].id !== first.id, { message: 'replacement key' });
                await waitFor(() => bgUser(ctx.db).api_key_id === ourKeys(fake)[0].id, { message: 'stored replacement' });
            },
        },
        {
            name: 'sign-in deletes unused background keys and leaves other keys alone', maps: 'background.test.js (exact through sign-in)',
            async run(ctx) {
                const { fake } = ctx;
                await ctx.idle();
                const add = (name) => { const key = { id: randomUUID(), secret: randomUUID(), name, permissions: ['asset.read'] }; fake.apiKeys.set(key.id, key); return key; };
                const leftovers = [add(KEY_NAME), add(KEY_NAME)];
                const other = add('wallpapers-by-vincent');
                await ctx.signedIn();
                await waitFor(() => ourKeys(fake).length === 1, { message: 'leftover keys deleted' });
                assert.ok(!leftovers.some(k => k.id === ourKeys(fake)[0].id));
                assert.ok(fake.apiKeys.has(other.id), 'keys of other apps stay');
                fake.apiKeys.delete(other.id);
            },
        },
        {
            name: 'webhooks need the per-user secret', maps: 'background.test.js (exact over HTTP)',
            async run(ctx) {
                const { fake, server } = ctx;
                await ctx.idle();
                const secret = bgUser(ctx.db).webhook_secret;
                const hook = (user, value, body) => fetch(`${server.local}/hooks/immich/${user}`, { method: 'POST', headers: { 'content-type': 'application/json', ...(value ? { 'x-editor-photos-secret': value } : {}) }, body: JSON.stringify(body) });
                const id = randomUUID();
                assert.equal((await hook(FAKE_USER.id, 'wrong', { data: { asset: { id } } })).status, 403);
                assert.equal((await hook(FAKE_USER.id, null, { data: { asset: { id } } })).status, 403);
                assert.equal((await hook('someone-else', secret, { data: { asset: { id } } })).status, 403);
                const ok = await hook(FAKE_USER.id, secret, { data: { asset: { id } } });
                assert.equal(ok.status, 202);
                assert.deepEqual(await ok.json(), { ok: true });
                await waitFor(() => fake.requests.some(r => r.path === `/api/assets/${id}` && r.headers['x-api-key']), { message: 'the webhook asset is looked up' });
                fake.requests.length = 0;
                assert.equal((await hook(FAKE_USER.id, secret, { data: {} })).status, 202, 'malformed payloads are ignored');
                await sleep(500);
                assert.equal(ctx.db.prepare("SELECT COUNT(*) AS n FROM bg_jobs WHERE kind = 'new-asset'").get().n, 0);
                const forbidden = await hook(FAKE_USER.id, 'wrong', {});
                assert.deepEqual(await forbidden.json(), { error: 'forbidden' });
            },
        },
        {
            name: 'new uploads found by the poll or announced by the webhook get paired once both halves exist', maps: 'background.test.js new uploads … paired (approx: /api/background/check + webhook instead of runOnce/clock)',
            async run(ctx) {
                const { fake, server, state: { b } } = ctx;
                await ctx.idle();
                const now = new Date().toISOString();
                const jpeg = addAsset(fake, { name: 'PXL_20261118_120000000.RAW-01.jpg', takenAt: '2026-11-18T11:00:00.000Z', createdAt: now });
                assert.equal((await b.post('/api/background/check')).status, 200);
                await waitFor(() => fake.requests.some(r => r.path === '/api/search/metadata' && r.body?.originalFileName === 'PXL_20261118_120000000'), { message: 'pair search for the JPEG' });
                await sleep(300);
                assert.equal(fake.stackOf(jpeg.id), null, 'waits for the DNG');
                const raw = addAsset(fake, { name: 'PXL_20261118_120000000.RAW-02.ORIGINAL.dng', takenAt: '2026-11-18T11:00:00.000Z', createdAt: now });
                const secret = bgUser(ctx.db).webhook_secret;
                const hook = await fetch(`${server.local}/hooks/immich/${FAKE_USER.id}`, { method: 'POST', headers: { 'content-type': 'application/json', 'x-editor-photos-secret': secret }, body: JSON.stringify({ data: { asset: { id: raw.id } } }) });
                assert.equal(hook.status, 202);
                const s = await waitFor(() => fake.stackOf(jpeg.id)?.assetIds.includes(raw.id) && fake.stackOf(jpeg.id), { message: 'pair stacked after the DNG arrived' });
                assert.equal(s.primaryAssetId, jpeg.id);
            },
        },
        {
            name: 'unstacking only undoes stacks the app made, and turns background work off', maps: 'background.test.js unstacking … (exact over HTTP)',
            async run(ctx) {
                const { fake, state: { b } } = ctx;
                await ctx.idle();
                const own = fake.library[0].assets.filter(a => a.isImage).slice(0, 2);
                fake.tokens.add('t');
                await fetch(`${fake.url}/api/stacks`, { method: 'POST', headers: { authorization: 'Bearer t', 'content-type': 'application/json' }, body: JSON.stringify({ assetIds: own.map(a => a.id) }) });
                const appStacks = ctx.db.prepare('SELECT * FROM bg_raw_stacks WHERE user_id = ?').all(FAKE_USER.id);
                assert.ok(appStacks.length >= 2);
                const res = await b.request('/background/unstack-raw', { method: 'POST' });
                assert.equal(res.status, 200);
                const page = await res.text();
                assert.match(page, /RAW pairs unstacked/);
                assert.match(page, new RegExp(`${appStacks.length} RAW\\+JPEG stacks created by this app were removed`));
                for (const r of appStacks) assert.equal(fake.stackOf(r.jpeg_id), null);
                assert.ok(fake.stackOf(own[0].id), 'a stack the user made stays');
                await waitFor(async () => (await b.json('/api/background')).body.enabled === false, { message: 'disabled after unstacking' });
                assert.equal(ourKeys(fake).length, 0, 'its own key is deleted');
                assert.equal(fake.workflows.size, 0, 'and the webhook');
                assert.equal((await b.json('/api/background')).body.rawStacks, 0);
            },
        },
        {
            name: 'stopping background work deletes the key and the webhook', maps: 'background.test.js … stopping deletes key and webhook (exact over HTTP)',
            async run(ctx) {
                const { fake } = ctx;
                const b = await ctx.signedIn();
                await waitFor(() => bgUser(ctx.db)?.enabled === 1 && fake.workflows.size === 1, { message: 're-enabled with a webhook' });
                await ctx.idle();
                const res = await b.request('/background/stop', { method: 'POST' });
                assert.equal(res.status, 200);
                assert.equal(ourKeys(fake).length, 0);
                assert.equal(fake.workflows.size, 0);
                const row = bgUser(ctx.db);
                assert.deepEqual([row.enabled, row.api_key, row.api_key_id, row.workflow_id], [0, null, null, null]);
                assert.ok(row.webhook_secret, 'the webhook secret is kept for next time');
            },
        },
    ],
};
