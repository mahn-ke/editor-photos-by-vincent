// cleanup.test.js: cleanup card, notifications (Gotify), deleted-photo sweep, dismiss with trash.
// The original drives suggester/announcer with a stub grader and a fake clock; here the same
// states are seeded into the server's database and the background work is triggered over HTTP.
import { FAKE_USER, addAsset, assert, sleep, waitFor } from '../lib.mjs';

const HOUR = 3600e3;
const U = FAKE_USER.id;
const unused = new Set();
// Photos no scenario touched yet (library photos are old: the poll never picks them up)
function photos(ctx, n) {
    const list = [...ctx.fake.assets.values()].filter(a => a.isImage && !a.isTrashed && !ctx.fake.stackOf(a.id) && !unused.has(a.id) && !a.originalFileName).slice(0, n);
    for (const a of list) unused.add(a.id);
    return list;
}

const insertSuggestion = (ctx, id, assetId, { uploadedAt = Date.now() - HOUR, computedAt = Date.now(), embedding = null, scores = '{}', subjectAt = 1, features = '[]' } = {}) => ctx.write(
    `INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, embedding, subject_at)
     VALUES (?, ?, ?, ?, ?, 'ready', 'a', 'Look', '{}', '', 0.3, ?, ?, 0, ?, ?)`, id, U, assetId, uploadedAt, computedAt, features, scores, embedding ? JSON.stringify(embedding) : null, subjectAt);
const addCandidate = async (ctx, assetId, { processedAt = Date.now(), outcome = 'no-improvement' } = {}) => {
    await ctx.write('INSERT OR REPLACE INTO suggestion_assets (user_id, asset_id, processed_at, outcome) VALUES (?, ?, ?, ?)', U, assetId, processedAt, outcome);
    await ctx.write('INSERT OR IGNORE INTO cleanup_candidates (user_id, asset_id, added_at) VALUES (?, ?, ?)', U, assetId, processedAt);
};
const status = (ctx, id) => ctx.db.prepare('SELECT status FROM suggestions WHERE id = ?').get(id)?.status;
const candidateStatus = (ctx, id) => ctx.db.prepare('SELECT status FROM cleanup_candidates WHERE asset_id = ?').get(id)?.status;
const reset = async (ctx) => {
    await ctx.write("UPDATE suggestions SET status = 'superseded' WHERE status = 'ready'");
    await ctx.write("UPDATE cleanup_candidates SET status = 'kept' WHERE status = 'ready'");
    await ctx.write('UPDATE suggestions SET notified_at = 1 WHERE notified_at IS NULL');
    await ctx.write('UPDATE cleanup_candidates SET notified_at = 1 WHERE notified_at IS NULL');
};
// One poll (+ the subjects/announce job it queues); waits until the queue is idle again
async function poll(ctx) {
    const before = ctx.db.prepare('SELECT last_poll FROM bg_users WHERE user_id = ?').get(U)?.last_poll;
    assert.equal((await ctx.state.b.post('/api/background/check')).status, 200);
    await waitFor(() => ctx.db.prepare('SELECT last_poll FROM bg_users WHERE user_id = ?').get(U)?.last_poll !== before, { message: 'a poll' });
    await sleep(1500); // the subjects job runs 1 s after the poll
    await ctx.idle();
}

export default {
    name: 'cleanup',
    gotifyToken: 'app-token',
    async before(ctx) {
        ctx.state.b = await ctx.signedIn();
        await ctx.idle();
    },
    scenarios: [
        {
            name: 'photos without a suggestion become one cleanup card; Apply trashes the ticked ones with their RAW twin', maps: 'cleanup.test.js (approx: candidates seeded instead of a no-improvement grader)',
            async run(ctx) {
                const { fake, state: { b } } = ctx;
                const [plain, paired, kept, raw] = photos(ctx, 4);
                fake.stacks.set('st-pair', { id: 'st-pair', primaryAssetId: paired.id, assetIds: [paired.id, raw.id] });
                for (const p of [plain, paired, kept]) await addCandidate(ctx, p.id);
                const greeting = (await b.json('/api/suggestions')).body;
                assert.deepEqual(greeting.suggestions, []);
                assert.equal(greeting.window, null);
                assert.equal(greeting.text, null);
                assert.equal(greeting.cleanup.count, 3);
                assert.equal(greeting.cleanup.previewIds.length, 3);
                const candidates = (await b.json('/api/cleanup')).body.assetIds;
                assert.deepEqual(new Set(candidates), new Set([plain.id, paired.id, kept.id]));
                // An id that was never offered is ignored; `kept` was unticked
                const result = await b.post('/api/cleanup/apply', { trash: [plain.id, paired.id, '00000000-0000-4000-8000-0000000000aa', 'not-a-uuid'] });
                assert.equal(result.status, 200);
                assert.deepEqual(result.body, { trashed: 2, assets: 3 });
                assert.ok(plain.isTrashed && paired.isTrashed && raw.isTrashed, 'the RAW twin goes with its JPEG');
                assert.ok(!kept.isTrashed);
                assert.equal((await b.json('/api/suggestions')).body.cleanup, null, 'unticked photos are not offered again');
                assert.equal(candidateStatus(ctx, kept.id), 'kept');
                assert.equal(candidateStatus(ctx, plain.id), 'trashed');
                assert.equal((await b.post('/api/cleanup/apply', { trash: [] }, { origin: false })).status, 403);
            },
        },
        {
            name: 'edited, trashed and dismissed candidates drop out; screenshots and videos are never offered', maps: 'cleanup.test.js (approx: screenshot via /api/suggestions/prepare; edit via a real save)',
            async run(ctx) {
                const { fake, state: { b } } = ctx;
                const [a, bb, c, shot] = photos(ctx, 4);
                for (const p of [a, bb, c]) await addCandidate(ctx, p.id);
                shot.originalFileName = 'Screenshot_20261118.png';
                const video = [...fake.assets.values()].find(x => !x.isImage);
                assert.equal((await b.post('/api/suggestions/prepare', { assetIds: [shot.id, video.id] })).status, 202);
                await waitFor(() => ctx.db.prepare('SELECT outcome FROM suggestion_assets WHERE asset_id = ?').get(video.id), { message: 'prepare done' });
                assert.equal(ctx.db.prepare('SELECT outcome FROM suggestion_assets WHERE asset_id = ?').get(shot.id).outcome, 'screenshot');
                assert.equal(ctx.db.prepare('SELECT outcome FROM suggestion_assets WHERE asset_id = ?').get(video.id).outcome, 'not-a-photo');
                assert.equal((await b.json('/api/suggestions')).body.cleanup.count, 3);
                const job = await b.save(a.id, { recipe: { adjust: { contrast: 0.2 } } });
                assert.equal(job.status, 'done', job.error);
                assert.equal(candidateStatus(ctx, a.id), 'kept', 'edited: worth keeping after all');
                bb.isTrashed = true;
                assert.deepEqual((await b.json('/api/cleanup')).body.assetIds, [c.id]);
                assert.equal(candidateStatus(ctx, bb.id), 'gone');
                assert.deepEqual((await b.post('/api/cleanup/dismiss')).body, { ok: true });
                assert.equal((await b.json('/api/suggestions')).body.cleanup, null);
            },
        },
        {
            name: 'one notification per settled batch, a day after the first new suggestion, counting suggestion cards and the cleanup card', maps: 'cleanup.test.js (approx: timestamps seeded, announce via poll)',
            async run(ctx) {
                const { gotify, fake } = ctx;
                await reset(ctx);
                const [c1, f1, f2, k1] = photos(ctx, 4);
                await addCandidate(ctx, c1.id);
                await insertSuggestion(ctx, 'n1', f1.id, { embedding: [1, 0, 0] });
                await insertSuggestion(ctx, 'n2', f2.id, { embedding: [0.99, 0.1, 0] }); // same subject
                await insertSuggestion(ctx, 'n3', k1.id, { embedding: [0, 1, 0] });
                // A batch still being worked through: nothing goes out
                await ctx.write("INSERT INTO bg_jobs (user_id, kind, asset_id, run_after, first_seen) VALUES (?, 'suggest', 'busy-marker', ?, ?)", U, Date.now() + 24 * HOUR, Date.now());
                await poll(ctx);
                assert.equal(gotify.sent.length, 0, 'busy');
                await ctx.write("DELETE FROM bg_jobs WHERE asset_id = 'busy-marker'");
                await poll(ctx);
                assert.equal(gotify.sent.length, 0, 'waits a day after the first new suggestion');
                assert.equal(ctx.db.prepare("SELECT COUNT(*) AS n FROM suggestions WHERE id IN ('n1','n2','n3') AND notified_at IS NULL").get().n, 3);
                // A day later (as if processed 24 h ago)
                await ctx.write("UPDATE suggestions SET computed_at = ? WHERE id IN ('n1','n2','n3')", Date.now() - 24 * HOUR - 60000);
                await ctx.write('UPDATE suggestion_assets SET processed_at = ? WHERE asset_id = ?', Date.now() - 24 * HOUR - 60000, c1.id);
                await poll(ctx);
                await waitFor(() => gotify.sent.length === 1, { message: 'one notification' });
                const [sent] = gotify.sent;
                assert.equal(sent.url, '/message');
                assert.equal(sent.key, 'app-token');
                assert.equal(sent.body.title, 'editor.photos');
                assert.equal(sent.body.priority, 5);
                assert.equal(sent.body.message, '3 new photo suggestions - Tap to open and review!');
                assert.equal(sent.body.extras['client::notification'].click.url, `${ctx.server.publicBase}/`);
                await poll(ctx);
                assert.equal(gotify.sent.length, 1, 'each suggestion is announced once');
                assert.ok(fake.assets.has(f1.id));
            },
        },
        {
            name: 'uploads over a day end up in one notification; photos deleted meanwhile are dropped right before sending', maps: 'cleanup.test.js uploads over a day … (approx: timestamps seeded)',
            async run(ctx) {
                const { gotify } = ctx;
                await reset(ctx);
                gotify.sent.length = 0;
                const ps = photos(ctx, 5);
                const t = Date.now();
                const times = [t - 24.5 * HOUR, t - 22.5 * HOUR, t - 18.5 * HOUR, t - 18.4 * HOUR];
                for (let i = 0; i < 4; i++) await insertSuggestion(ctx, `day-${i}`, ps[i].id, { uploadedAt: times[i], computedAt: times[i], embedding: [0, 0, 0, 0].map((_, k) => (k === i ? 1 : 0)) });
                // Deleted after it was processed: swept before the notification
                await insertSuggestion(ctx, 'day-gone', ps[4].id, { uploadedAt: times[1], computedAt: times[1], embedding: [0.5, 0.5, 0.5, -0.5] });
                ps[4].isTrashed = true;
                await poll(ctx);
                await waitFor(() => gotify.sent.length === 1, { message: 'the day\'s notification' });
                assert.deepEqual(gotify.sent.map(m => m.body.message), ['4 new photo suggestions - Tap to open and review!']);
                assert.equal(status(ctx, 'day-gone'), 'deleted');
                await poll(ctx);
                assert.equal(gotify.sent.length, 1, 'nothing new');
                // The next suggestion starts a new day
                const [next] = photos(ctx, 1);
                await insertSuggestion(ctx, 'day-next', next.id, { embedding: [0.5, 0.5, 0.5, 0.5] });
                await poll(ctx);
                assert.equal(gotify.sent.length, 1, 'waiting');
                await ctx.write("UPDATE suggestions SET computed_at = ? WHERE id = 'day-next'", Date.now() - 25 * HOUR);
                await poll(ctx);
                await waitFor(() => gotify.sent.length === 2, { message: 'the next day\'s notification' });
                assert.equal(gotify.sent.at(-1).body.message, '1 new photo suggestion - Tap to open and review!');
            },
        },
        {
            name: 'deleting a photo removes its suggestions and counts as a dismissal; photos trashed by applying a suggestion do not', maps: 'cleanup.test.js sweep (exact semantics, triggered by a poll)',
            async run(ctx) {
                const { fake } = ctx;
                await reset(ctx);
                const [deleted, trashed, kept, applied, member, candidate] = photos(ctx, 6);
                const scores = JSON.stringify({ base: { aesthetic: 5 }, candidate: { aesthetic: 5.5 } });
                const features = JSON.stringify(new Array(12).fill(0.5));
                const t = Date.now();
                for (const [id, asset] of [['del-1', deleted], ['del-2', deleted], ['trash-1', trashed], ['keep-1', kept], ['applied-1', applied], ['member-1', member]]) await insertSuggestion(ctx, id, asset.id, { uploadedAt: t, scores, features });
                await ctx.write("UPDATE suggestions SET status = 'applied', subject = ? WHERE id = 'applied-1'", JSON.stringify({ keep: applied.id, ids: [member.id] }));
                await ctx.write('INSERT INTO cleanup_candidates (user_id, asset_id, added_at) VALUES (?, ?, ?)', U, candidate.id, t);
                const dismissed = () => ctx.db.prepare("SELECT * FROM feedback_events WHERE action = 'dismissed' ORDER BY id").all();
                const before = dismissed().length;
                fake.assets.delete(deleted.id); // deleted for good
                trashed.isTrashed = true;
                member.isTrashed = true; // trashed by the apply of its subject
                candidate.isTrashed = true;
                await poll(ctx);
                assert.deepEqual(['del-1', 'del-2', 'trash-1', 'keep-1', 'member-1'].map(id => status(ctx, id)), ['deleted', 'deleted', 'deleted', 'ready', 'superseded']);
                assert.equal((await ctx.state.b.json('/api/suggestions/del-1/before')).status, 404);
                const events = dismissed().slice(before);
                assert.equal(events.length, 3, 'the learner sees them as dismissed');
                assert.deepEqual(new Set(events.map(e => e.asset_id)), new Set([deleted.id, trashed.id]));
                assert.equal(JSON.parse(events[0].detail).implicit, 'photo-deleted');
                assert.deepEqual(JSON.parse(events[0].detail).pair, { winner: { aesthetic: 5 }, loser: { aesthetic: 5.5 } });
                assert.equal(events[0].reward, -1);
                assert.ok(!(await ctx.state.b.json(`/api/suggestions?asset=${trashed.id}`)).body.suggestions.length);
                assert.equal(candidateStatus(ctx, candidate.id), 'gone');
                await poll(ctx);
                assert.equal(dismissed().length, before + 3, 'each one counts once');
            },
        },
        {
            name: 'dismissing with the deletion dialog trashes the chosen photos of the subject; the suggestion goes either way', maps: 'cleanup.test.js dismissAndTrash (exact over POST /api/suggestions/:id/dismiss)',
            async run(ctx) {
                const { fake, state: { b } } = ctx;
                await reset(ctx);
                const [own, sibling, other, kept, outside, keepOnly] = Array.from({ length: 6 }, (_, i) => addAsset(fake, { id: `00000000-0000-4000-8000-00000000d00${i}`, name: `dt-${i}.jpg`, takenAt: '2026-11-18T10:00:00.000Z', ratio: 1.5 }));
                const scores = JSON.stringify({ base: { aesthetic: 5 }, candidate: { aesthetic: 5.5 } });
                const t = Date.now();
                await insertSuggestion(ctx, 'dt-1', own.id, { uploadedAt: t, scores });
                await insertSuggestion(ctx, 'dt-2', own.id, { uploadedAt: t, scores });
                await insertSuggestion(ctx, 'dt-other', other.id, { uploadedAt: t, scores });
                await insertSuggestion(ctx, 'dt-keep', keepOnly.id, { uploadedAt: t, scores });
                await ctx.write('UPDATE suggestions SET subject = ? WHERE id = ?', JSON.stringify({ keep: own.id, ids: [sibling.id, other.id, kept.id] }), 'dt-1');
                await ctx.write('UPDATE suggestions SET subject = ? WHERE id = ?', JSON.stringify({ keep: keepOnly.id, ids: [] }), 'dt-keep');
                const dismissed = () => ctx.db.prepare("SELECT * FROM feedback_events WHERE action = 'dismissed' ORDER BY id").all();
                const before = dismissed().length;
                // `kept` was tapped to keep; `outside` is not part of the subject and is ignored
                const result = await b.post('/api/suggestions/dt-1/dismiss', { trash: [own.id, sibling.id, other.id, outside.id] });
                assert.equal(result.status, 200);
                assert.deepEqual(result.body, { ok: true, trashed: 3, deleted: true });
                assert.ok(own.isTrashed && sibling.isTrashed && other.isTrashed);
                assert.ok(!kept.isTrashed && !outside.isTrashed);
                assert.deepEqual(['dt-1', 'dt-2', 'dt-other'].map(id => status(ctx, id)), ['deleted', 'superseded', 'superseded']);
                assert.equal((await b.json('/api/suggestions/dt-1/after')).status, 404);
                assert.equal((await b.post('/api/suggestions/dt-1/dismiss', { trash: [kept.id] })).status, 404, 'only once');
                // Keeping the suggestion's own photo: just dismissed
                const keepRes = await b.post('/api/suggestions/dt-keep/dismiss', { trash: ['00000000-0000-4000-8000-0000000000ff'] });
                assert.deepEqual(keepRes.body, { ok: true, trashed: 0, deleted: false });
                assert.equal(status(ctx, 'dt-keep'), 'dismissed');
                assert.ok(!keepOnly.isTrashed);
                const events = dismissed().slice(before);
                assert.deepEqual(events.map(e => JSON.parse(e.detail)).map(({ trashed, kept: k }) => ({ trashed, kept: k })), [{ trashed: 3, kept: 1 }, { trashed: 0, kept: 1 }]);
                // Without photos to trash: a plain dismissal
                const [plain] = photos(ctx, 1);
                await insertSuggestion(ctx, 'dt-plain', plain.id, { uploadedAt: t, scores });
                assert.deepEqual((await b.post('/api/suggestions/dt-plain/dismiss', {})).body, { ok: true, trashed: 0 });
                assert.equal(status(ctx, 'dt-plain'), 'dismissed');
                assert.equal((await b.post('/api/suggestions/nope/dismiss', {})).status, 404);
                const count = dismissed().length;
                await poll(ctx);
                assert.equal(dismissed().length, count, 'the sweep counts none of them again');
            },
        },
    ],
};
