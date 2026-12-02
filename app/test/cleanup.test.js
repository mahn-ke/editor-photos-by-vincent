import assert from 'node:assert/strict';
import http from 'node:http';
import { mkdtempSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import sharp from 'sharp';
import { after, before, test } from 'node:test';
import { createImmichClient } from '../src/immich.js';
import { createLearner } from '../src/learn.js';
import { pixelStats } from '../src/ml/grader.js';
import { createAnnouncer, createNotifier, NOTIFY_DELAY_MS, suggestionsMessage } from '../src/notify.js';
import { armPriors, createSuggester } from '../src/suggest.js';
import { FAKE_USER, generateLibrary, startFakeImmich } from './fake-immich.js';
import { silentLog } from './helpers.js';

// A grader under which no edit ever helps: every photo ends up without a suggestion
const grader = {
    async score(img) {
        return { aesthetic: 5, quality: 0.5, ...pixelStats(img) };
    },
    judge: () => ({ improved: false, gain: 0, reasons: [], aesthetic: 0 }),
};

let fake, suggester, clock, db, learner;
before(async () => {
    fake = await startFakeImmich({ library: generateLibrary({ months: 1, now: new Date('2026-11-18T12:00:00Z') }) });
    db = new DatabaseSync(':memory:');
    clock = Date.UTC(2026, 10, 18, 12);
    learner = createLearner({ db, priors: armPriors(), now: () => clock });
    // Plain grey previews: no horizon to straighten, whatever fonts the fake draws with
    const grey = await sharp({ create: { width: 600, height: 400, channels: 3, background: '#808080' } }).jpeg().toBuffer();
    const immich = { ...createImmichClient({ baseUrl: fake.url }), media: async () => new Response(grey, { headers: { 'content-type': 'image/jpeg' } }) };
    suggester = createSuggester({ db, immich, grader, learner, dataDir: mkdtempSync(path.join(tmpdir(), 'ep-')), log: silentLog, now: () => clock });
    fake.tokens.add('t');
});
after(() => fake.close());

// Photos not processed by an earlier test
const photos = () => [...fake.assets.values()].filter(a => a.isImage && !a.isTrashed && !fake.stackOf(a.id)
    && !db.prepare('SELECT 1 FROM suggestion_assets WHERE asset_id = ?').get(a.id));

test('photos without a suggestion become one cleanup card; Apply trashes the ticked ones with their RAW twin', async () => {
    const [plain, paired, kept] = photos();
    const raw = [...fake.assets.values()].find(a => a.isImage && a.id !== plain.id && a.id !== paired.id && a.id !== kept.id && !fake.stackOf(a.id));
    fake.stacks.set('st-pair', { id: 'st-pair', primaryAssetId: paired.id, assetIds: [paired.id, raw.id] });

    for (const p of [plain, paired, kept]) assert.equal(await suggester.process(FAKE_USER.id, 't', p.id), 'no-improvement');
    const greeting = suggester.greeting(FAKE_USER.id);
    assert.deepEqual(greeting.suggestions, []);
    assert.equal(greeting.cleanup.count, 3);
    assert.equal(greeting.cleanup.previewIds.length, 3);

    const candidates = await suggester.cleanupCandidates(FAKE_USER.id, 't');
    assert.deepEqual(new Set(candidates), new Set([plain.id, paired.id, kept.id]));

    // An id that was never offered is ignored; `kept` was unticked
    const result = await suggester.applyCleanup(FAKE_USER.id, 't', [plain.id, paired.id, 'not-offered']);
    assert.deepEqual(result, { trashed: 2, assets: 3 });
    assert.ok(plain.isTrashed && paired.isTrashed && raw.isTrashed, 'the RAW twin goes with its JPEG');
    assert.ok(!kept.isTrashed);
    assert.equal(suggester.greeting(FAKE_USER.id).cleanup, null, 'unticked photos are not offered again');
});

test('edited, trashed and dismissed candidates drop out; screenshots and videos are never offered', async () => {
    const [a, b, c, shot] = photos();
    for (const p of [a, b, c]) await suggester.process(FAKE_USER.id, 't', p.id);
    shot.originalFileName = 'Screenshot_20261118.png';
    assert.equal(await suggester.process(FAKE_USER.id, 't', shot.id), 'screenshot');
    assert.equal(suggester.greeting(FAKE_USER.id).cleanup.count, 3);

    suggester.manualEdit(FAKE_USER.id, a.id, {});
    b.isTrashed = true;
    assert.deepEqual(await suggester.cleanupCandidates(FAKE_USER.id, 't'), [c.id]);
    suggester.dismissCleanup(FAKE_USER.id);
    assert.equal(suggester.greeting(FAKE_USER.id).cleanup, null);
});

// A Gotify stand-in that records what it was sent
async function startGotify() {
    const sent = [];
    const server = http.createServer((req, res) => {
        let body = '';
        req.on('data', chunk => { body += chunk; });
        req.on('end', () => {
            sent.push({ key: req.headers['x-gotify-key'], url: req.url, body: JSON.parse(body) });
            res.writeHead(200, { 'content-type': 'application/json' }).end('{}');
        });
    });
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    return { sent, url: `http://127.0.0.1:${server.address().port}`, close: () => new Promise(resolve => server.close(resolve)) };
}

const insertSuggestion = (id, assetId, { uploadedAt = clock - 3600e3, computedAt = clock, embedding = null, scores = '{}' } = {}) => db.prepare(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, embedding, subject_at)
    VALUES (?, ?, ?, ?, ?, 'ready', 'a', 'Look', '{}', '', 0.3, '[]', ?, 0, ?, 1)`).run(id, FAKE_USER.id, assetId, uploadedAt, computedAt, scores, embedding ? JSON.stringify(embedding) : null);

test('one notification per settled batch, a day after the first new suggestion, counting suggestion cards and the cleanup card', async () => {
    const gotify = await startGotify();
    const { sent } = gotify;
    try {
        const notifier = createNotifier({ url: gotify.url, token: 'app-token', log: silentLog });
        const announce = createAnnouncer({ suggester, notifier, baseUrl: 'https://editor.example', now: () => clock, log: silentLog });
        const [photo] = photos();
        await suggester.process(FAKE_USER.id, 't', photo.id); // a new cleanup candidate
        // …and three suggestions with their subjects prepared: two cards
        const insert = db.prepare(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, embedding, subject_at)
            VALUES (?, ?, ?, ?, ?, 'ready', 'a', 'Look', '{}', '', 0.3, '[]', '{}', 0, ?, 1)`);
        insert.run('n1', FAKE_USER.id, 'food-1', clock - 3600e3, clock, JSON.stringify([1, 0, 0]));
        insert.run('n2', FAKE_USER.id, 'food-2', clock - 3600e3, clock, JSON.stringify([0.99, 0.1, 0])); // same subject
        insert.run('n3', FAKE_USER.id, 'skyline', clock - 3600e3, clock, JSON.stringify([0, 1, 0]));

        assert.equal(await announce(FAKE_USER.id, { suggest: 2, subjects: 1 }), 'busy', 'waits for the batch to settle');
        assert.equal(await announce(FAKE_USER.id, { subjects: 1, poll: 1 }), 'waiting', 'waits a day after the first new suggestion');
        assert.equal(sent.length, 0);
        clock += NOTIFY_DELAY_MS;
        assert.equal(await announce(FAKE_USER.id, { subjects: 1, poll: 1 }), 'sent');
        assert.equal(sent.length, 1);
        assert.equal(sent[0].url, '/message');
        assert.equal(sent[0].key, 'app-token');
        assert.equal(sent[0].body.message, '3 new photo suggestions - Tap to open and review!');
        assert.equal(sent[0].body.extras['client::notification'].click.url, 'https://editor.example/');

        assert.equal(await announce(FAKE_USER.id, {}), 'nothing', 'each suggestion is announced once');
        assert.equal(sent.length, 1);
        assert.equal(suggestionsMessage(1), '1 new photo suggestion - Tap to open and review!');
    } finally {
        await gotify.close();
    }
});

test('uploads over a day end up in one notification, sent 24 hours after the first suggestion', async () => {
    const gotify = await startGotify();
    try {
        const notifier = createNotifier({ url: gotify.url, token: 'app-token', log: silentLog });
        const announce = createAnnouncer({ suggester, notifier, baseUrl: 'https://editor.example', now: () => clock, log: silentLog });
        const start = clock;
        const hours = h => start + h * 3600e3;
        // 1 PM: one suggestion, 3 PM: one, 5 PM: none, 7 PM: two (different subjects each)
        const batches = [[0, [[1, 0, 0, 0]]], [2, [[0, 1, 0, 0]]], [4, []], [6, [[0, 0, 1, 0], [0, 0, 0, 1]]]];
        let n = 0;
        for (const [h, embeddings] of batches) {
            clock = hours(h);
            for (const embedding of embeddings) insertSuggestion(`day-${n}`, `day-asset-${n++}`, { uploadedAt: clock, embedding });
            assert.equal(await announce(FAKE_USER.id, {}), 'waiting');
        }
        clock = hours(23.75);
        assert.equal(await announce(FAKE_USER.id, {}), 'waiting');
        assert.equal(gotify.sent.length, 0);
        clock = hours(24);
        assert.equal(await announce(FAKE_USER.id, {}), 'sent');
        assert.deepEqual(gotify.sent.map(m => m.body.message), ['4 new photo suggestions - Tap to open and review!']);
        assert.equal(await announce(FAKE_USER.id, {}), 'nothing');

        // The next suggestion starts a new day
        clock = hours(25);
        insertSuggestion('day-next', 'day-asset-next', { uploadedAt: clock, embedding: [0.5, 0.5, 0.5, 0.5] });
        assert.equal(await announce(FAKE_USER.id, {}), 'waiting');
        clock = hours(49);
        let swept = false;
        assert.equal(await announce(FAKE_USER.id, {}, { beforeSend: async () => { swept = true; } }), 'sent');
        assert.ok(swept, 'deleted photos are checked right before sending');
        assert.equal(gotify.sent.at(-1).body.message, '1 new photo suggestion - Tap to open and review!');
    } finally {
        await gotify.close();
    }
});

test('deleting a photo removes its suggestions and counts as a dismissal; photos trashed by applying a suggestion do not', async () => {
    // Earlier tests' suggestions point at made-up photos
    db.prepare("UPDATE suggestions SET status = 'superseded' WHERE status = 'ready'").run();
    db.prepare("UPDATE cleanup_candidates SET status = 'kept' WHERE status = 'ready'").run();
    const [deleted, trashed, kept, applied, member, candidate] = photos();
    const scores = JSON.stringify({ base: { aesthetic: 5 }, candidate: { aesthetic: 5.5 } });
    insertSuggestion('del-1', deleted.id, { uploadedAt: clock, scores });
    insertSuggestion('del-2', deleted.id, { uploadedAt: clock, scores });
    insertSuggestion('trash-1', trashed.id, { uploadedAt: clock, scores });
    insertSuggestion('keep-1', kept.id, { uploadedAt: clock, scores });
    insertSuggestion('applied-1', applied.id, { uploadedAt: clock, scores });
    insertSuggestion('member-1', member.id, { uploadedAt: clock, scores });
    db.prepare("UPDATE suggestions SET status = 'applied', subject = ? WHERE id = 'applied-1'").run(JSON.stringify({ keep: applied.id, ids: [member.id] }));
    db.prepare('INSERT INTO cleanup_candidates (user_id, asset_id, added_at) VALUES (?, ?, ?)').run(FAKE_USER.id, candidate.id, clock);
    const dismissalsBefore = db.prepare("SELECT COUNT(*) AS n FROM feedback_events WHERE action = 'dismissed'").get().n;

    fake.assets.delete(deleted.id); // deleted for good
    trashed.isTrashed = true;
    member.isTrashed = true; // trashed by the apply of its subject
    candidate.isTrashed = true;
    const result = await suggester.sweepDeleted(FAKE_USER.id, 't');
    assert.deepEqual(result, { dismissed: 3, retired: 1, cleanup: 1 });

    const status = id => db.prepare('SELECT status FROM suggestions WHERE id = ?').get(id).status;
    assert.deepEqual(['del-1', 'del-2', 'trash-1', 'keep-1', 'member-1'].map(status), ['deleted', 'deleted', 'deleted', 'ready', 'superseded']);
    assert.equal(suggester.preview(FAKE_USER.id, 'del-1', 'before'), null);
    const events = db.prepare("SELECT * FROM feedback_events WHERE action = 'dismissed'").all().slice(dismissalsBefore);
    assert.equal(events.length, 3, 'the learner sees them as dismissed');
    assert.deepEqual(new Set(events.map(e => e.asset_id)), new Set([deleted.id, trashed.id]));
    assert.equal(JSON.parse(events[0].detail).implicit, 'photo-deleted');
    assert.ok(!suggester.forAsset(FAKE_USER.id, trashed.id).length);
    assert.equal(db.prepare('SELECT status FROM cleanup_candidates WHERE asset_id = ?').get(candidate.id).status, 'gone');
    assert.deepEqual(await suggester.sweepDeleted(FAKE_USER.id, 't'), { dismissed: 0, retired: 0, cleanup: 0 }, 'each one counts once');
});

test('dismissing with the deletion dialog trashes the chosen photos of the subject; the suggestion goes either way', async () => {
    db.prepare("UPDATE suggestions SET status = 'superseded' WHERE status = 'ready'").run();
    const [own, sibling, other, kept, outside, keepOnly] = Array.from({ length: 6 }, (_, i) => {
        const id = `00000000-0000-4000-8000-00000000d00${i}`;
        fake.assets.set(id, { id, ratio: 1.5, isImage: true, fileCreatedAt: '2026-11-18T10:00:00.000', localOffsetHours: 0, duration: null, stack: null, originalFileName: `dt-${i}.jpg` });
        return fake.assets.get(id);
    });
    const scores = JSON.stringify({ base: { aesthetic: 5 }, candidate: { aesthetic: 5.5 } });
    insertSuggestion('dt-1', own.id, { uploadedAt: clock, scores });
    insertSuggestion('dt-2', own.id, { uploadedAt: clock, scores });
    insertSuggestion('dt-other', other.id, { uploadedAt: clock, scores });
    insertSuggestion('dt-keep', keepOnly.id, { uploadedAt: clock, scores });
    db.prepare('UPDATE suggestions SET subject = ? WHERE id = ?').run(JSON.stringify({ keep: own.id, ids: [sibling.id, other.id, kept.id] }), 'dt-1');
    db.prepare('UPDATE suggestions SET subject = ? WHERE id = ?').run(JSON.stringify({ keep: keepOnly.id, ids: [] }), 'dt-keep');
    const dismissalsBefore = db.prepare("SELECT COUNT(*) AS n FROM feedback_events WHERE action = 'dismissed'").get().n;
    const status = id => db.prepare('SELECT status FROM suggestions WHERE id = ?').get(id).status;

    // `kept` was tapped to keep; `outside` is not part of the subject and is ignored
    const result = await suggester.dismissAndTrash(FAKE_USER.id, 't', 'dt-1', [own.id, sibling.id, other.id, outside.id]);
    assert.deepEqual(result, { trashed: 3, deleted: true });
    assert.ok(own.isTrashed && sibling.isTrashed && other.isTrashed);
    assert.ok(!kept.isTrashed && !outside.isTrashed);
    assert.deepEqual(['dt-1', 'dt-2', 'dt-other'].map(status), ['deleted', 'superseded', 'superseded']);
    assert.equal(suggester.preview(FAKE_USER.id, 'dt-1', 'after'), null);
    assert.equal(await suggester.dismissAndTrash(FAKE_USER.id, 't', 'dt-1', [kept.id]), null, 'only once');

    // Keeping the suggestion's own photo: just dismissed
    assert.deepEqual(await suggester.dismissAndTrash(FAKE_USER.id, 't', 'dt-keep', []), { trashed: 0, deleted: false });
    assert.equal(status('dt-keep'), 'dismissed');
    assert.ok(!keepOnly.isTrashed);
    const events = db.prepare("SELECT * FROM feedback_events WHERE action = 'dismissed'").all().slice(dismissalsBefore);
    assert.deepEqual(events.map(e => JSON.parse(e.detail)).map(({ trashed, kept: k }) => ({ trashed, kept: k })), [{ trashed: 3, kept: 1 }, { trashed: 0, kept: 1 }]);
    assert.deepEqual(await suggester.sweepDeleted(FAKE_USER.id, 't'), { dismissed: 0, retired: 0, cleanup: 0 }, 'the sweep counts none of them again');
});

test('without a Gotify token nothing is sent, and old suggestions are not announced later', async () => {
    const insert = db.prepare(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, subject_at)
        VALUES ('q1', ?, 'quiet', ?, ?, 'ready', 'a', 'Look', '{}', '', 0.3, '[]', '{}', 0, 1)`);
    insert.run(FAKE_USER.id, clock - 3600e3, clock);
    const announce = createAnnouncer({ suggester, notifier: createNotifier({ url: 'http://unused', token: '' }), baseUrl: 'https://editor.example', log: silentLog });
    assert.equal(await announce(FAKE_USER.id, {}), 'disabled');
    assert.equal(suggester.pendingNotification(FAKE_USER.id).count, 0);
});
