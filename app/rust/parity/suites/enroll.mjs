// enroll.test.js (+ the localhost part of background.test.js)
import { FAKE_USER, assert, bgUser, sleep, waitFor } from '../lib.mjs';

const keyPosts = fake => fake.requests.filter(r => r.method === 'POST' && r.path === '/api/api-keys').length;
const ourKeys = fake => [...fake.apiKeys.values()].filter(k => k.name === 'editor.photos background');

export default {
    name: 'enroll',
    scenarios: [
        {
            name: 'sign-in on localhost enables background work without a webhook', maps: 'background.test.js new uploads … (no webhook for localhost part, exact)',
            async run(ctx) {
                const b = await ctx.signedIn();
                ctx.state.b = b;
                await waitFor(() => bgUser(ctx.db)?.api_key, { message: 'bg_users row' });
                await ctx.idle();
                assert.equal(ctx.fake.workflows.size, 0, 'no webhook for localhost');
                const status = await b.json('/api/background');
                assert.equal(status.status, 200);
                assert.deepEqual(Object.keys(status.body).sort(), ['enabled', 'lastPoll', 'pending', 'rawStacks', 'webhook']);
                assert.equal(status.body.enabled, true);
                assert.equal(status.body.webhook, false);
                assert.equal(status.body.rawStacks, 0);
                assert.ok(status.body.lastPoll, 'polled once after sign-in');
                assert.equal(typeof status.body.pending, 'object');
            },
        },
        {
            name: 'an existing session without background setup is enrolled once on its next request', maps: 'enroll.test.js (approx: row dropped while signed in)',
            async run(ctx) {
                const { b } = ctx.state;
                ctx.fake.apiKeys.clear();
                await ctx.write('DELETE FROM bg_users WHERE user_id = ?', FAKE_USER.id);
                ctx.fake.requests.length = 0;
                await b.request('/api/background');
                await waitFor(() => bgUser(ctx.db)?.api_key, { message: 're-enrolment' });
                await b.request('/api/background');
                await b.request('/');
                await sleep(500);
                assert.equal(keyPosts(ctx.fake), 1, 'enrolled once');
                assert.equal(ourKeys(ctx.fake).length, 1);
                assert.equal(bgUser(ctx.db).api_key_id, ourKeys(ctx.fake)[0].id);
            },
        },
        {
            name: 'a user who turned background work off is not re-enrolled', maps: 'enroll.test.js (approx: /background/stop then a request)',
            async run(ctx) {
                const { b } = ctx.state;
                const stop = await b.request('/background/stop', { method: 'POST' });
                assert.equal(stop.status, 200);
                assert.match(await stop.text(), /Background work stopped/);
                assert.equal(ourKeys(ctx.fake).length, 0, 'its key is deleted');
                const row = bgUser(ctx.db);
                assert.equal(row.enabled, 0);
                assert.equal(row.api_key, null);
                ctx.fake.requests.length = 0;
                await b.request('/api/background');
                await b.request('/');
                await sleep(800);
                assert.equal(keyPosts(ctx.fake), 0);
                assert.equal((await b.json('/api/background')).body.enabled, false);
                assert.equal((await b.request('/background/stop', { method: 'POST', origin: false })).status, 403, 'same-origin only');
            },
        },
        {
            name: 'signing in again turns background work back on', maps: 'background.js ensureUser (new, exact)',
            async run(ctx) {
                await ctx.signedIn();
                await waitFor(() => bgUser(ctx.db)?.enabled === 1 && bgUser(ctx.db)?.api_key, { message: 're-enabled' });
                assert.equal(ourKeys(ctx.fake).length, 1);
            },
        },
    ],
};
