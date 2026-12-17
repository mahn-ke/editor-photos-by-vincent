// suggest.test.js — with the real CLIP grader (MODEL_DIR), so what gets suggested is checked by
// its properties; the parts the grader does not decide (windows, tweaks, skips) are exact.
import { writeFileSync, mkdirSync } from 'node:fs';
import path from 'node:path';
import { HERE, FAKE_USER, addSyntheticPhoto, assert, editsOf, sharp, waitFor } from '../lib.mjs';

const U = FAKE_USER.id;
const HOUR = 3600e3;
const OUTCOME = /^(suggested:[12]|no-improvement|screen)$/;
const outcomeOf = (ctx, id) => ctx.db.prepare('SELECT outcome, processed_at FROM suggestion_assets WHERE user_id = ? AND asset_id = ?').get(U, id);

async function prepare(ctx, ids) {
    const res = await ctx.state.b.post('/api/suggestions/prepare', { assetIds: ids });
    assert.equal(res.status, 202);
    await waitFor(() => ids.every(id => outcomeOf(ctx, id)), { timeout: 240000, message: 'photos processed' });
    // …then their subjects are prepared, and the run ends
    await waitFor(() => ctx.db.prepare("SELECT COUNT(*) AS n FROM suggestions WHERE user_id = ? AND status = 'ready' AND subject_at IS NULL").get(U).n === 0, { timeout: 120000, message: 'subjects prepared' });
    await waitFor(async () => {
        const again = await ctx.state.b.post('/api/suggestions/prepare', { assetIds: [] });
        return again.status === 202 && again.body.total === 0;
    }, { message: 'prepare finished' });
}

async function seedSuggestion(ctx, id, assetId, { uploadedAt = Date.now() - HOUR, recipe = { adjust: { pop: 0.2, saturation: 0.1 } }, arm = 'enhance' } = {}) {
    await ctx.write(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, subject_at)
        VALUES (?, ?, ?, ?, ?, 'ready', ?, 'Enhance', ?, '', 0.3, ?, ?, 0, 1)`, id, U, assetId, uploadedAt, Date.now(), arm, JSON.stringify(recipe),
    JSON.stringify(new Array(12).fill(0.4)), JSON.stringify({ candidate: { aesthetic: 5.5, quality: 0.6 }, base: { aesthetic: 5, quality: 0.5 } }));
}

export default {
    name: 'suggest',
    needsModels: true,
    async before(ctx) {
        ctx.state.b = await ctx.signedIn();
        await ctx.idle();
    },
    scenarios: [
        {
            name: 'prepares suggestions with previews for new photos, shows them in the greeting, and learns from a dismissal', maps: 'suggest.test.js (approx: real grader, property-based)',
            async run(ctx) {
                const { fake, state: { b } } = ctx;
                const photos = [];
                for (let seed = 1; seed <= 6; seed++) photos.push(await addSyntheticPhoto(fake, { width: 1200, height: 900, seed: 100 + seed, takenAt: new Date(Date.now() - (2 + seed) * HOUR).toISOString(), createdAt: new Date(Date.now() - HOUR).toISOString() }));
                ctx.state.photos = photos;
                await prepare(ctx, photos.map(p => p.id));
                const outcomes = photos.map(p => outcomeOf(ctx, p.id).outcome);
                for (const o of outcomes) assert.match(o, OUTCOME);
                ctx.state.outcomes = outcomes;
                mkdirSync(path.join(HERE, 'results'), { recursive: true });
                const arms = photos.map(p => ctx.db.prepare('SELECT arm, gain FROM suggestions WHERE asset_id = ? ORDER BY rank').all(p.id).map(r => `${r.arm} ${r.gain.toFixed(3)}`));
                writeFileSync(path.join(HERE, 'results', `suggest-${ctx.kind}.json`), JSON.stringify({ outcomes, arms }, null, 2));
                for (const p of photos) {
                    const e = ctx.db.prepare('SELECT embedding FROM asset_embeddings WHERE user_id = ? AND asset_id = ?').get(U, p.id);
                    assert.ok(e, 'every scored photo keeps its embedding');
                    const v = JSON.parse(e.embedding);
                    assert.equal(v.length, 512);
                    assert.ok(Math.abs(Math.hypot(...v) - 1) < 0.02, 'normalised');
                    assert.ok(v.every(x => Math.round(x * 1000) / 1000 === x), 'rounded to 3 decimals');
                }
                const rows = ctx.db.prepare("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready'").all(U);
                for (const [i, p] of photos.entries()) {
                    const mine = rows.filter(r => r.asset_id === p.id);
                    const m = /^suggested:(\d)$/.exec(outcomes[i]);
                    assert.equal(mine.length, m ? Number(m[1]) : 0, `rows of ${outcomes[i]}`);
                    if (!m) assert.equal(ctx.db.prepare('SELECT status FROM cleanup_candidates WHERE asset_id = ?').get(p.id)?.status, 'ready', 'offered for cleanup instead');
                    for (const r of mine) {
                        assert.equal(r.uploaded_at, Date.parse(fake.assets.get(p.id).createdAt));
                        assert.equal(r.taken_at, Date.parse(`${fake.assets.get(p.id).fileCreatedAt}Z`));
                        assert.equal(JSON.parse(r.recipe).v, 1, 'normalised recipe');
                        assert.equal(JSON.parse(r.features).length, 12);
                        const scores = JSON.parse(r.scores);
                        assert.ok(scores.base.aesthetic > 0 && scores.candidate.aesthetic > 0 && !('embedding' in scores.base));
                        assert.deepEqual(Object.keys(scores.base), ['aesthetic', 'quality', 'beauty', 'natural', 'exposure', 'level', 'screen', 'night', 'clipped', 'colourfulness']);
                        assert.equal(JSON.parse(r.embedding).length, 512);
                        assert.ok(r.subject_at, 'subject prepared before it is shown');
                        assert.ok(r.notified_at, 'prepared on request: not announced');
                        for (const which of ['before', 'after']) {
                            const res = await b.request(`/api/suggestions/${r.id}/${which}`);
                            assert.equal(res.status, 200);
                            assert.equal(res.headers.get('content-type'), 'image/jpeg');
                            assert.equal(res.headers.get('cache-control'), 'private, max-age=86400');
                            const bytes = Buffer.from(await res.arrayBuffer());
                            assert.ok(bytes.length > 1000);
                            const meta = await sharp(bytes).metadata();
                            if (which === 'before') assert.equal(Math.max(meta.width, meta.height), 1024, 'previews are 1024 px on the long side');
                            else assert.ok(Math.max(meta.width, meta.height) <= 1024, 'the edit of the preview (straightening crops)');
                        }
                    }
                }
                assert.ok(rows.length > 0, `at least one of the synthetic photos gets a suggestion (outcomes: ${outcomes.join(', ')})`);
                const greeting = (await b.json('/api/suggestions')).body;
                assert.equal(greeting.window, '2 hours');
                assert.equal(greeting.text, 'Based on your uploads in the last 2 hours, here are some edits');
                const [item] = greeting.suggestions;
                assert.ok(photos.some(p => p.id === item.assetId));
                assert.equal(typeof item.summary, 'string');
                assert.equal((await fetch(`${ctx.server.local}/api/mobile/suggestions/${item.id}/after`, { headers: { authorization: `Bearer ${[...fake.tokens].at(-1)}` } })).status, 200);
                const dismissed = await b.post(`/api/suggestions/${item.id}/dismiss`, {});
                assert.deepEqual(dismissed.body, { ok: true, trashed: 0 });
                const events = ctx.db.prepare("SELECT * FROM feedback_events WHERE user_id = ? AND action = 'dismissed'").all(U);
                assert.equal(events.length, 1);
                assert.equal(events[0].reward, -1);
                assert.equal(events[0].asset_id, item.assetId);
                assert.ok(ctx.db.prepare('SELECT COUNT(*) AS n FROM learner_models WHERE user_id = ?').get(U).n >= 1, 'learner state stored');
                assert.ok(!(await b.json('/api/suggestions')).body.suggestions.some(s => s.id === item.id));
            },
        },
        {
            name: 'each photo is processed once', maps: 'suggest.test.js (exact: done-before)',
            async run(ctx) {
                const [p] = ctx.state.photos;
                const before = outcomeOf(ctx, p.id);
                const rows = ctx.db.prepare('SELECT COUNT(*) AS n FROM suggestions').get().n;
                await prepare(ctx, [p.id]);
                assert.deepEqual(outcomeOf(ctx, p.id), before);
                assert.equal(ctx.db.prepare('SELECT COUNT(*) AS n FROM suggestions').get().n, rows);
            },
        },
        {
            name: 'older uploads widen the greeting window', maps: 'suggest.test.js (approx: seeded row instead of a stub-grader suggestion)',
            async run(ctx) {
                const { b } = ctx.state;
                for (const s of (await b.json('/api/suggestions')).body.suggestions) await b.post(`/api/suggestions/${s.id}/dismiss`, {});
                await ctx.write("UPDATE suggestions SET status = 'superseded' WHERE status = 'ready'");
                const asset = ctx.fake.library[0].assets.filter(a => a.isImage)[1];
                await seedSuggestion(ctx, 'old-1', asset.id, { uploadedAt: Date.now() - 2.5 * 24 * HOUR });
                assert.equal((await b.json('/api/suggestions')).body.window, '3 days');
                await ctx.write("UPDATE suggestions SET uploaded_at = ? WHERE id = 'old-1'", Date.now() - 27 * 24 * HOUR);
                assert.equal((await b.json('/api/suggestions')).body.window, '4 weeks');
                await ctx.write("UPDATE suggestions SET uploaded_at = ? WHERE id = 'old-1'", Date.now() - 29 * 24 * HOUR);
                assert.deepEqual((await b.json('/api/suggestions')).body.suggestions, []);
            },
        },
        {
            name: 'accepting with tweaks teaches strength; edited photos and RAW halves are skipped', maps: 'suggest.test.js (exact through a save with suggestionId)',
            async run(ctx) {
                const { fake, state: { b } } = ctx;
                const [photo, sibling, edited, raw] = fake.library[0].assets.filter(a => a.isImage).slice(4, 8);
                const recipe = { adjust: { pop: 0.2, saturation: 0.1 } };
                await seedSuggestion(ctx, 'tw-1', photo.id, { recipe });
                await seedSuggestion(ctx, 'tw-2', photo.id, { recipe: { adjust: { contrast: 0.3 } }, arm: 'dynamic' });
                const item = (await b.json(`/api/suggestions?asset=${photo.id}`)).body.suggestions.find(s => s.id === 'tw-1');
                assert.ok(item);
                const tweaked = { ...item.recipe, adjust: { ...item.recipe.adjust, pop: Math.min(1, item.recipe.adjust.pop + 0.3) } };
                const job = await b.save(photo.id, { recipe: tweaked, suggestionId: 'tw-1' });
                assert.equal(job.status, 'done', job.error);
                assert.equal(editsOf(fake, photo.id).at(-1).source, 'suggestion');
                const status = id => ctx.db.prepare('SELECT status FROM suggestions WHERE id = ?').get(id).status;
                assert.equal(status('tw-1'), 'applied');
                assert.equal(status('tw-2'), 'superseded', 'siblings of the same photo retire');
                const ev = ctx.db.prepare("SELECT * FROM feedback_events WHERE action = 'tweaked' AND arm = 'enhance'").get();
                assert.ok(ev, 'tweaked event');
                assert.equal(ev.reward, 0.7);
                const detail = JSON.parse(ev.detail);
                assert.ok(Math.abs(detail.delta.pop - 0.3) < 1e-9);
                assert.deepEqual(detail.pair, { winner: { aesthetic: 5.5, quality: 0.6 }, loser: { aesthetic: 5, quality: 0.5 } });
                const state = JSON.parse(ctx.db.prepare('SELECT state FROM learner_models WHERE user_id = ? ORDER BY version DESC').get(U).state);
                assert.equal(state.strength.pop.n, 1, 'strength model trained on the tweak');
                assert.ok(state.arms.enhance.n >= 1);
                assert.ok(state.preference.n >= 1);
                fake.metadata.set(edited.id, new Map([['editor-photos', { v: 1, edits: [{ id: 'e' }] }]]));
                raw.originalFileName = 'PXL_20261118_101010101.RAW-02.ORIGINAL.dng';
                fake.metadata.set(sibling.id, new Map([['editor-photos-render', { v: 1, originalId: photo.id, editId: 'x' }]]));
                await prepare(ctx, [edited.id, raw.id, sibling.id]);
                assert.equal(outcomeOf(ctx, edited.id).outcome, 'already-edited');
                assert.equal(outcomeOf(ctx, raw.id).outcome, 'raw-half');
                assert.equal(outcomeOf(ctx, sibling.id).outcome, 'already-edited');
            },
        },
        {
            name: 'learner versions: at most five snapshots per user are kept', maps: 'learn.js store/prune (new, exact)',
            async run(ctx) {
                const { b } = ctx.state;
                const assets = ctx.fake.library[1].assets.filter(a => a.isImage).slice(0, 7);
                for (const [i, a] of assets.entries()) {
                    await seedSuggestion(ctx, `lv-${i}`, a.id);
                    await b.post(`/api/suggestions/lv-${i}/dismiss`, {});
                }
                const versions = ctx.db.prepare('SELECT version FROM learner_models WHERE user_id = ? ORDER BY version').all(U).map(r => r.version);
                assert.equal(versions.length, 5);
                assert.deepEqual(versions, [...Array(5).keys()].map(k => versions[0] + k), 'consecutive');
            },
        },
    ],
};
