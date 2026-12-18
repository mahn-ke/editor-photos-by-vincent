// cleanup.test.js "without a Gotify token nothing is sent, and old suggestions are not announced later"
import { FAKE_USER, assert, waitFor } from '../lib.mjs';

export default {
    name: 'notifyoff',
    gotifyToken: '',
    scenarios: [
        {
            name: 'without a Gotify token nothing is sent, and old suggestions are not announced later', maps: 'cleanup.test.js (approx: poll-triggered)',
            async run(ctx) {
                const b = await ctx.signedIn();
                await ctx.idle();
                const asset = ctx.fake.library[0].assets.find(a => a.isImage);
                const old = Date.now() - 30 * 3600e3;
                await ctx.write(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, subject_at)
                    VALUES ('q1', ?, ?, ?, ?, 'ready', 'a', 'Look', '{}', '', 0.3, '[]', '{}', 0, 1)`, FAKE_USER.id, asset.id, old, old);
                assert.equal((await b.post('/api/background/check')).status, 200);
                await waitFor(() => ctx.db.prepare("SELECT notified_at FROM suggestions WHERE id = 'q1'").get().notified_at, { message: 'marked as announced', timeout: 60000 });
                assert.equal(ctx.gotify.sent.length, 0);
                assert.equal(ctx.db.prepare("SELECT status FROM suggestions WHERE id = 'q1'").get().status, 'ready');
            },
        },
    ],
};
