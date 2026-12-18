// edits.test.js
import { FAKE_USER, assert, editsOf, sharp } from '../lib.mjs';
import { exifFields } from './render.mjs';

const RECIPE = { geometry: { angle: 2.5 }, adjust: { contrast: 0.3, pop: 0.2 } };
const images = fake => fake.library[0].assets.filter(a => a.isImage);

export default {
    name: 'edits',
    async before(ctx) {
        ctx.state.photo = images(ctx.fake)[0];
        ctx.state.b = await ctx.signedIn();
    },
    scenarios: [
        {
            name: 'the editor page and context require a session', maps: 'edits.test.js editor (exact)',
            async run({ browser, state: { photo, b } }) {
                const anon = browser();
                const page = await anon.request(`/edit/${photo.id}`);
                assert.equal(page.status, 302);
                assert.match(page.headers.get('location'), /^\/auth\/login\?return=%2Fedit%2F/);
                assert.equal((await anon.request(`/api/edit/${photo.id}`)).status, 401);
                assert.equal((await b.request('/edit/not-a-uuid')).status, 404);
                const editor = await b.request(`/edit/${photo.id}`);
                assert.equal(editor.status, 200);
                const html = await editor.text();
                assert.match(html, new RegExp(`data-asset="${photo.id}"`));
                assert.match(html, /\/static\/edit\/editor\.js/);
                assert.equal((await b.json('/api/edit/not-a-uuid')).status, 400);
            },
        },
        {
            name: 'context of an unedited photo starts from an empty recipe and hides people data', maps: 'edits.test.js editor (exact)',
            async run({ state: { photo, b } }) {
                const { status, body } = await b.json(`/api/edit/${photo.id}`);
                assert.equal(status, 200);
                assert.equal(body.original.id, photo.id);
                assert.equal(body.editable, true);
                assert.deepEqual(body.edits, []);
                assert.equal(body.recipe.geometry.angle, 0);
                assert.equal(body.previewUrl, `/media/${photo.id}/preview`);
                assert.equal(body.stackId, null);
                assert.equal(body.shownEditId, null);
                assert.equal(body.original.mime, 'image/jpeg');
                assert.doesNotMatch(JSON.stringify(body), /Should never leave the server/);
                assert.deepEqual(Object.keys(body.recipe), ['v', 'source', 'geometry', 'adjust', 'filter', 'tools', 'advanced']);
            },
        },
        {
            name: 'saving renders, uploads, stacks the new version on top and records the edit', maps: 'edits.test.js editor (exact; onEvent not observable)',
            async run({ fake, state: { photo, b } }) {
                const job = await b.save(photo.id, { recipe: RECIPE, source: 'manual' });
                assert.equal(job.status, 'done', job.error);
                assert.equal(job.step, 'Saved');
                const result = job.result;
                const rendered = fake.assets.get(result.renderedAssetId);
                assert.ok(rendered, 'uploaded');
                assert.match(rendered.originalFileName, /-edit-1\.jpg$/);
                const meta = await sharp(fake.uploads.get(rendered.id)).metadata();
                assert.equal(meta.format, 'jpeg');
                assert.ok(meta.exif, 'carries EXIF dates');
                assert.equal(exifFields(meta.exif).Software, 'editor.photos.by.vincent.mahn.ke');
                assert.equal(result.width, meta.width);
                assert.equal(result.height, meta.height);
                assert.equal(result.from, 'original');
                assert.ok(rendered.dateTimeOriginal, 'timeline date copied from the original');
                assert.equal(rendered.latitude, 53.55);
                assert.equal(fake.metadata.get(rendered.id).get('editor-photos-render').originalId, photo.id);
                const s = fake.stackOf(photo.id);
                assert.equal(s.primaryAssetId, rendered.id);
                assert.deepEqual(s.assetIds.sort(), [photo.id, rendered.id].sort());
                const edits = editsOf(fake, photo.id);
                assert.equal(edits.length, 1);
                assert.equal(edits[0].recipe.geometry.angle, 2.5);
                assert.equal(edits[0].source, 'manual');
                assert.equal(edits[0].from, 'original');
                assert.equal(edits[0].renderedAssetId, rendered.id);
                assert.match(edits[0].createdAt, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/);
                assert.equal(fake.metadata.get(photo.id).get('editor-photos').v, 1);
                assert.ok(fake.copies.some(c => c.sourceId === photo.id && c.targetId === rendered.id && c.albums && c.sharedLinks && c.favorite && c.sidecar && c.stack === false));
            },
        },
        {
            name: 'opening a rendered version edits its original, starting from the shown recipe', maps: 'edits.test.js editor (exact)',
            async run({ fake, state: { photo, b } }) {
                const [edit] = editsOf(fake, photo.id);
                const { body } = await b.json(`/api/edit/${edit.renderedAssetId}`);
                assert.equal(body.original.id, photo.id);
                assert.equal(body.shownEditId, edit.id);
                assert.equal(body.recipe.adjust.contrast, 0.3);
                assert.equal(body.edits.length, 1);
                assert.equal(body.edits[0].summary, 'Straighten +2.5°, Contrast +0.30, Pop +0.20');
                assert.ok(body.stackId);
            },
        },
        {
            name: 'a second save merges into the same stack and becomes the shown version', maps: 'edits.test.js editor (exact)',
            async run({ fake, state: { photo, b } }) {
                const job = await b.save(photo.id, { recipe: { ...RECIPE, filter: { id: 'mono', strength: 1 } }, source: 'suggestion' });
                assert.equal(job.status, 'done', job.error);
                const s = fake.stackOf(photo.id);
                assert.equal(s.primaryAssetId, job.result.renderedAssetId);
                assert.equal(s.assetIds.length, 3);
                assert.equal(editsOf(fake, photo.id).length, 2);
                assert.equal(editsOf(fake, photo.id)[1].source, 'manual', 'only a real suggestion id marks a save as suggestion');
                assert.match(fake.assets.get(job.result.renderedAssetId).originalFileName, /-edit-2\.jpg$/);
            },
        },
        {
            name: 'switching the shown version moves the stack primary', maps: 'edits.test.js editor (exact)',
            async run({ fake, state: { photo, b } }) {
                const [first] = editsOf(fake, photo.id);
                const res = await b.post(`/api/edit/${photo.id}/show`, { editId: first.id });
                assert.equal(res.status, 200);
                assert.deepEqual(res.body, { ok: true });
                assert.equal(fake.stackOf(photo.id).primaryAssetId, first.renderedAssetId);
                await b.post(`/api/edit/${photo.id}/show`, { editId: null });
                assert.equal(fake.stackOf(photo.id).primaryAssetId, photo.id);
                assert.equal((await b.post(`/api/edit/${photo.id}/show`, { editId: 'nope' })).status, 404);
                assert.equal((await b.post(`/api/edit/${photo.id}/show`, { editId: 5 })).status, 400);
            },
        },
        {
            name: 'discarding the shown version hands over to the newest remaining one, then trashes it', maps: 'edits.test.js editor (exact)',
            async run({ fake, state: { photo, b } }) {
                const [first, second] = editsOf(fake, photo.id);
                await b.post(`/api/edit/${photo.id}/show`, { editId: first.id });
                const res = await b.post(`/api/edit/${photo.id}/discard`, { editId: first.id });
                assert.equal(res.status, 200);
                assert.deepEqual(res.body, { remaining: 1 });
                assert.equal(fake.assets.get(first.renderedAssetId).isTrashed, true);
                const s = fake.stackOf(photo.id);
                assert.equal(s.primaryAssetId, second.renderedAssetId);
                assert.ok(!s.assetIds.includes(first.renderedAssetId));
                assert.deepEqual(editsOf(fake, photo.id).map(e => e.id), [second.id]);
            },
        },
        {
            name: 'discarding all edits dissolves the stack and removes the metadata', maps: 'edits.test.js editor (exact)',
            async run({ fake, state: { photo, b } }) {
                const [second] = editsOf(fake, photo.id);
                const res = await b.post(`/api/edit/${photo.id}/discard`, { all: true });
                assert.equal(res.status, 200);
                assert.deepEqual(res.body, { remaining: 0 });
                assert.equal(fake.stackOf(photo.id), null);
                assert.equal(fake.assets.get(second.renderedAssetId).isTrashed, true);
                assert.equal(fake.metadata.get(photo.id).has('editor-photos'), false);
                assert.equal(fake.assets.get(photo.id).isTrashed ?? false, false, 'the original is never trashed');
            },
        },
        {
            name: 'refuses empty edits, unknown edits and cross-origin writes', maps: 'edits.test.js editor (exact)',
            async run({ server, state: { photo, b } }) {
                const job = await b.save(photo.id, { recipe: {} });
                assert.equal(job.status, 'error');
                assert.match(job.error, /Nothing to save/);
                assert.equal(job.unauthorized, false);
                const unknown = await b.post(`/api/edit/${photo.id}/discard`, { editId: 'nope' });
                assert.equal(unknown.status, 404);
                assert.deepEqual(unknown.body, { error: 'No such edit' });
                assert.equal((await b.post(`/api/edit/${photo.id}/discard`, {})).status, 400);
                const crossOrigin = await fetch(`${server.local}/api/edit/${photo.id}/discard`, {
                    method: 'POST',
                    headers: { 'content-type': 'application/json', cookie: b.cookieHeader(), origin: 'https://evil.example' },
                    body: JSON.stringify({ all: true }),
                });
                assert.equal(crossOrigin.status, 403);
                assert.equal(await crossOrigin.text(), 'Cross-origin request refused');
            },
        },
        {
            name: 'a video is not editable and cannot be saved', maps: 'edits.js type check (new, exact)',
            async run({ fake, state: { b } }) {
                const video = fake.library[0].assets.find(a => !a.isImage) ?? fake.library[1].assets.find(a => !a.isImage);
                const ctx = await b.json(`/api/edit/${video.id}`);
                assert.equal(ctx.status, 200);
                assert.equal(ctx.body.editable, false);
                const job = await b.save(video.id, { recipe: RECIPE });
                assert.equal(job.status, 'error');
                assert.equal(job.error, 'Only photos can be edited');
            },
        },
        {
            name: 'jobs are private to their user', maps: 'edits.test.js editor (approx: one fake user, unknown/foreign ids → 404)',
            async run({ browser, state: { photo, b } }) {
                const started = await b.post(`/api/edit/${photo.id}/save`, { recipe: RECIPE });
                assert.equal(started.status, 202);
                assert.match(started.body.jobId, /^[0-9a-f-]{36}$/);
                assert.equal((await b.json('/api/jobs/00000000-0000-4000-8000-000000000000')).status, 404);
                assert.equal((await browser().json(`/api/jobs/${started.body.jobId}`)).status, 401, 'needs a session');
                const job = await b.waitJob(started.body.jobId);
                assert.equal(job.status, 'done');
                assert.equal(job.token, undefined, 'the token never leaves the server');
                assert.equal(job.userId, FAKE_USER.id);
                await b.post(`/api/edit/${photo.id}/discard`, { all: true });
            },
        },
        {
            name: 'save & replace original: the edit takes the original\'s place, the original goes to the trash', maps: 'edits.test.js apply and replace original (exact)',
            async run({ fake, state: { b } }) {
                const other = images(fake)[1];
                const job = await b.save(other.id, { recipe: RECIPE, replace: true });
                assert.equal(job.status, 'done', job.error);
                assert.equal(job.result.replaced, true);
                const rendered = job.result.renderedAssetId;
                assert.equal(fake.assets.get(other.id).isTrashed, true, 'original in trash');
                assert.equal(fake.stackOf(rendered), null, 'no stack left with only the new photo');
                const history = fake.metadata.get(rendered).get('editor-photos').edits;
                assert.equal(history.at(-1).replacedOriginalId, other.id);
                assert.equal(fake.metadata.get(rendered).get('editor-photos-render').replacedOriginalId, other.id);
                const { body } = await b.json(`/api/edit/${rendered}`);
                assert.equal(body.original.id, rendered, 'the new photo is its own original now');
            },
        },
        {
            name: 'apply a suggestion: the original stays under the edit, the other photos of the subject (and their stacks) go to the trash', maps: 'edits.test.js apply and trash the rest of the subject (approx: via POST /api/suggestions/:id/apply)',
            async run({ fake, write, db, state: { b } }) {
                const [kept, similar, twin, rawTwin] = images(fake).slice(4, 8);
                fake.tokens.add('t');
                await fetch(`${fake.url}/api/stacks`, { method: 'POST', headers: { authorization: 'Bearer t', 'content-type': 'application/json' }, body: JSON.stringify({ assetIds: [kept.id, rawTwin.id] }) });
                const twinJob = await b.save(twin.id, { recipe: RECIPE }); // a stack the trash must not split
                assert.equal(twinJob.status, 'done', twinJob.error);
                const twinStack = fake.stackOf(twin.id);
                const now = Date.now();
                await write(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank, subject, subject_at)
                    VALUES ('apply-1', ?, ?, ?, ?, 'ready', 'learned-vivid', 'Vivid look', ?, '', 0.3, ?, ?, 0, ?, ?)`,
                FAKE_USER.id, kept.id, now - 3600e3, now, JSON.stringify(RECIPE), JSON.stringify(new Array(12).fill(0.5)),
                JSON.stringify({ base: { aesthetic: 5 }, candidate: { aesthetic: 5.5 } }), JSON.stringify({ keep: kept.id, ids: [similar.id, twin.id, rawTwin.id] }), now);
                const subject = await b.json('/api/suggestions/apply-1/subject');
                assert.equal(subject.status, 200);
                assert.deepEqual(subject.body, { assetId: kept.id, keepsRaw: false, others: [similar.id, twin.id, rawTwin.id] });
                const started = await b.post('/api/suggestions/apply-1/apply', { trashSubject: [similar.id, twin.id, kept.id, rawTwin.id, 'not-in-subject'] });
                assert.equal(started.status, 202);
                const job = await b.waitJob(started.body.jobId);
                assert.equal(job.status, 'done', job.error);
                const result = job.result;
                assert.equal(fake.assets.get(kept.id).isTrashed ?? false, false, 'original stays');
                assert.equal(fake.stackOf(kept.id).primaryAssetId, result.renderedAssetId, 'edit on top');
                assert.deepEqual(new Set(fake.stackOf(kept.id).assetIds), new Set([kept.id, result.renderedAssetId]), 'a stack of the original and the edit');
                assert.equal(fake.assets.get(rawTwin.id).isTrashed, true, 'RAW twin trashed');
                assert.equal(fake.assets.get(result.renderedAssetId).isTrashed ?? false, false);
                assert.equal(fake.assets.get(similar.id).isTrashed, true);
                for (const id of twinStack.assetIds) assert.equal(fake.assets.get(id).isTrashed, true, 'whole stack of a trashed photo');
                assert.deepEqual(new Set(result.trashed), new Set([similar.id, rawTwin.id, ...twinStack.assetIds]));
                assert.equal(editsOf(fake, kept.id).at(-1).source, 'suggestion');
                assert.equal(db.prepare("SELECT status FROM suggestions WHERE id = 'apply-1'").get().status, 'applied');
                assert.equal(db.prepare("SELECT COUNT(*) AS n FROM feedback_events WHERE action = 'applied' AND arm = 'learned-vivid'").get().n, 1, 'the learner hears about it');
                assert.equal((await b.post('/api/suggestions/apply-1/apply', {})).status, 404, 'only ready suggestions apply');
            },
        },
        {
            name: 'apply keeps a well-matched RAW as the original', maps: 'edits.test.js apply keeps a well-matched RAW (not portable)',
            skip: 'needs a stub rawService (or RAW_EDITS=1 with a real Pixel DNG); RAW_EDITS is off in production and this path is not exercised by any test of the Rust port',
            async run() {},
        },
    ],
};
