// subjects.test.js — greeting per subject, and the subject of a suggestion (prepared before it is shown)
import { FAKE_USER, addAsset, assert, waitFor } from '../lib.mjs';

const U = FAKE_USER.id;

export default {
    name: 'subjects',
    async before(ctx) {
        ctx.state.b = await ctx.signedIn();
        await ctx.idle();
    },
    scenarios: [
        {
            name: 'the greeting shows one suggestion per subject: the best edit of the most interesting photo', maps: 'subjects.test.js (exact; real asset ids so the sweep keeps them)',
            async run(ctx) {
                const [food1, food2, skyline, sauce] = ctx.fake.library[0].assets.filter(a => a.isImage);
                const now = Date.now();
                const s = aesthetic => JSON.stringify({ base: { aesthetic }, candidate: {} });
                const rows = [
                    ['f1', food1.id, 'Vivid look', 0.5, s(5.5), [1, 0, 0]],
                    ['f2', food2.id, 'Deep blue sky', 0.3, s(5.5), [0.98, 0.2, 0]],
                    ['f3', food1.id, 'Gentle enhance', 0.2, s(5.5), [1, 0, 0]],
                    ['k1', skyline.id, 'Deep blue sky', 0.3, s(6.4), [0, 1, 0]],
                    ['c1', sauce.id, 'Warm lift', 0.45, s(4.0), [0, 0, 1]],
                ];
                for (const [id, asset, name, gain, scores, embedding] of rows) {
                    await ctx.write(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, embedding, subject_at)
                        VALUES (?, ?, ?, ?, ?, 'ready', 'a', ?, '{"adjust":{"pop":0.2}}', 'because', ?, '[]', ?, 0, ?, 1)`, id, U, asset, now - 3600e3, now, name, gain, scores, JSON.stringify(embedding));
                }
                const g = (await ctx.state.b.json('/api/suggestions')).body;
                assert.deepEqual(g.suggestions.map(x => x.id), ['k1', 'f1', 'c1'], 'one card per subject, striking photos first, mundane last');
                assert.equal(g.window, '2 hours');
                assert.equal(g.text, 'Based on your uploads in the last 2 hours, here are some edits');
                assert.deepEqual(g.suggestions[0], { id: 'k1', assetId: skyline.id, name: 'Deep blue sky', why: 'because', summary: 'Pop +0.20', recipe: { adjust: { pop: 0.2 } } });
                assert.equal(g.cleanup, null);
                assert.ok(ctx.db.prepare("SELECT shown_at FROM suggestions WHERE id = 'k1'").get().shown_at > now - 60000, 'marked as shown');
                assert.equal(ctx.db.prepare("SELECT shown_at FROM suggestions WHERE id = 'f2'").get().shown_at, null);
                const one = (await ctx.state.b.json('/api/suggestions/k1')).body;
                assert.deepEqual(one, { id: 'k1', assetId: skyline.id, name: 'Deep blue sky', why: 'because', recipe: { adjust: { pop: 0.2 } }, status: 'ready' });
                const forAsset = (await ctx.state.b.json(`/api/suggestions?asset=${food1.id}`)).body.suggestions;
                assert.deepEqual(forAsset.map(x => x.id).sort(), ['f1', 'f3']);
                const mobile = await fetch(`${ctx.server.local}/api/mobile/suggestions`, { headers: { authorization: `Bearer ${[...ctx.fake.tokens].at(-1)}` } }).then(r => r.json());
                assert.deepEqual(mobile.suggestions.map(x => x.id), ['k1', 'f1', 'c1']);
                await ctx.write("UPDATE suggestions SET status = 'superseded' WHERE status = 'ready'");
            },
        },
        {
            name: 'a suggestion\'s subject: similar photos taken around the same time, stack by stack, prepared before it is shown', maps: 'subjects.test.js (approx: partner-owned photo and the RAW-keeping variant not representable)',
            async run(ctx) {
                const { fake, state: { b } } = ctx;
                const taken = '2025-06-01T21:10:00.000Z';
                const a = {};
                for (const name of ['sky', 'sky-raw', 'sky-old-edit', 'sky-2', 'sky-2-raw', 'sky-3', 'sky-darker', 'sky-trashed', 'gym']) {
                    a[name] = addAsset(fake, {
                        name: name === 'sky-raw' ? 'PXL_1.RAW-01.dng' : `${name}.jpg`,
                        takenAt: name === 'sky-darker' ? '2025-06-01T21:40:00.000Z' : taken,
                        createdAt: '2025-06-02T08:00:00.000Z',
                        ...(name === 'sky-trashed' ? { isTrashed: true } : {}),
                    });
                }
                const id = n => a[n].id;
                fake.stacks.set('st-sky', { id: 'st-sky', primaryAssetId: id('sky'), assetIds: [id('sky'), id('sky-raw'), id('sky-old-edit')] });
                fake.stacks.set('st-2', { id: 'st-2', primaryAssetId: id('sky-2'), assetIds: [id('sky-2'), id('sky-2-raw')] });
                fake.metadata.set(id('sky-old-edit'), new Map([['editor-photos-render', { v: 1, originalId: id('sky'), editId: 'e' }]]));
                const now = Date.now();
                await ctx.write(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, embedding)
                    VALUES ('s1', ?, ?, ?, ?, 'ready', 'a', 'Deep blue sky', '{}', '', 0.3, '[]', '{}', 0, ?)`, U, id('sky'), now - 3600e3, now, JSON.stringify([1, 0, 0]));
                for (const [n, e] of [['sky-2', [0.98, 0.2, 0]], ['sky-2-raw', [1, 0, 0]], ['sky-3', [0.97, 0.24, 0]], ['sky-darker', [0.85, 0.527, 0]], ['sky-trashed', [1, 0, 0]], ['gym', [0, 1, 0]]]) {
                    await ctx.write('INSERT INTO asset_embeddings (user_id, asset_id, embedding) VALUES (?, ?, ?)', U, id(n), JSON.stringify(e));
                }
                const shown = (await b.json('/api/suggestions')).body.suggestions;
                assert.equal(shown.length, 0, 'not shown before its subject is known');
                const expected = ['sky-2', 'sky-2-raw', 'sky-3', 'sky-darker', 'sky-raw'].map(id).sort();
                // Prepared by the background job after a poll (or on demand by the subject route)
                assert.equal((await b.post('/api/background/check')).status, 200);
                await waitFor(() => ctx.db.prepare("SELECT subject_at FROM suggestions WHERE id = 's1'").get().subject_at, { message: 'subject prepared in the background', timeout: 60000 });
                assert.deepEqual((await b.json('/api/suggestions')).body.suggestions.map(x => x.id), ['s1']);
                const stored = JSON.parse(ctx.db.prepare("SELECT subject, taken_at FROM suggestions WHERE id = 's1'").get().subject);
                assert.equal(stored.keep, id('sky'));
                assert.deepEqual([...stored.ids].sort(), expected, 'own RAW twin and other stacks member by member, earlier edits kept');
                assert.equal(ctx.db.prepare("SELECT taken_at FROM suggestions WHERE id = 's1'").get().taken_at, Date.parse(taken));
                const subject = (await b.json('/api/suggestions/s1/subject')).body;
                assert.equal(subject.assetId, id('sky'));
                assert.equal(subject.keepsRaw, false);
                assert.deepEqual([...subject.others].sort(), expected);
                // Members that left the library since are not listed
                a['sky-3'].isTrashed = true;
                assert.deepEqual([...(await b.json('/api/suggestions/s1/subject')).body.others].sort(), expected.filter(x => x !== id('sky-3')));
                a['sky-3'].isTrashed = false;
                // Stored formats from earlier versions: a plain list, and { keep, ids } listing the camera JPEG
                await ctx.write("UPDATE suggestions SET subject = ? WHERE id = 's1'", JSON.stringify([id('sky-3')]));
                assert.deepEqual((await b.json('/api/suggestions/s1/subject')).body, { assetId: id('sky'), keepsRaw: false, others: [id('sky-3')] });
                await ctx.write("UPDATE suggestions SET subject = ? WHERE id = 's1'", JSON.stringify({ keep: id('sky-raw'), ids: [id('sky'), id('sky-3')] }));
                assert.deepEqual((await b.json('/api/suggestions/s1/subject')).body, { assetId: id('sky-raw'), keepsRaw: true, others: [id('sky-3')] });
                assert.equal((await b.json('/api/suggestions/nope/subject')).status, 404);
            },
        },
        {
            name: 'the subject route computes a subject on demand when none is stored', maps: 'suggest.js staleSubjects + subject() (new, exact)',
            async run(ctx) {
                const { state: { b } } = ctx;
                await ctx.write("UPDATE suggestions SET subject_at = NULL, subject = NULL WHERE id = 's1'");
                const subject = await b.json('/api/suggestions/s1/subject');
                assert.equal(subject.status, 200);
                assert.ok(subject.body.others.length >= 4);
                assert.ok(ctx.db.prepare("SELECT subject_at FROM suggestions WHERE id = 's1'").get().subject_at, 'stored');
            },
        },
    ],
};
