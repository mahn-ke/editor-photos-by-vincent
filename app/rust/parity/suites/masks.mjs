// Tools masks (sky, subject, depth, faces) with the real models, and saving with tools.
// The masks and the tools render are kept in results/masks-<server>/ for the JS/Rust comparison.
import { mkdirSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { HERE, addSyntheticPhoto, assert, sharp } from '../lib.mjs';

export const TOOLS_RECIPE = { adjust: { contrast: 0.1 }, tools: { sky: { palette: 'radiant', strength: 0.8 }, colorFocus: { strength: 0.4 }, blur: { strength: 0.5, focus: { x: 0.62, y: 0.4 } } } };

export default {
    name: 'masks',
    needsModels: true,
    async before(ctx) {
        ctx.state.b = await ctx.signedIn();
        ctx.state.photo = await addSyntheticPhoto(ctx.fake, { width: 1600, height: 1200, seed: 7, takenAt: '2026-05-01T12:00:00.000Z' });
        ctx.state.dir = path.join(HERE, 'results', `masks-${ctx.kind}`);
        rmSync(ctx.state.dir, { recursive: true, force: true });
        mkdirSync(ctx.state.dir, { recursive: true });
    },
    scenarios: [
        {
            name: 'masks are computed from the preview on first use, then cached', maps: 'server.js /api/assets/:id/masks (new)',
            async run({ state: { b, photo, dir }, fake }) {
                const res = await b.json(`/api/assets/${photo.id}/masks`, {});
                assert.equal(res.status, 200, JSON.stringify(res.body));
                const info = res.body;
                assert.deepEqual(Object.keys(info), ['width', 'height', 'faces', 'kinds', 'coverage']);
                assert.equal(info.width, 768);
                assert.equal(info.height, 576);
                assert.deepEqual(info.kinds, ['sky', 'subject', 'depth']);
                assert.ok(Array.isArray(info.faces));
                for (const k of info.kinds) assert.ok(info.coverage[k] >= 0 && info.coverage[k] <= 1, k);
                assert.ok(info.coverage.sky > 0.15, `the synthetic sky is found (${info.coverage.sky})`);
                writeFileSync(path.join(dir, 'info.json'), JSON.stringify(info, null, 2));
                const previews = fake.requests.filter(r => r.path === `/api/assets/${photo.id}/thumbnail`).length;
                assert.deepEqual((await b.json(`/api/assets/${photo.id}/masks`)).body, info, 'cached');
                assert.equal(fake.requests.filter(r => r.path === `/api/assets/${photo.id}/thumbnail`).length, previews, 'no second preview download');
            },
        },
        {
            name: 'mask PNGs are served to users who can see the photo', maps: 'server.js /api/assets/:id/masks/:kind (new)',
            async run({ state: { b, photo, dir }, browser, server, fake }) {
                for (const kind of ['sky', 'subject', 'depth']) {
                    for (const suffix of ['.png', '']) {
                        const res = await b.request(`/api/assets/${photo.id}/masks/${kind}${suffix}`);
                        assert.equal(res.status, 200, kind);
                        assert.equal(res.headers.get('content-type'), 'image/png');
                        assert.equal(res.headers.get('cache-control'), 'private, max-age=86400');
                        const bytes = Buffer.from(await res.arrayBuffer());
                        writeFileSync(path.join(dir, `${kind}.png`), bytes);
                        const meta = await sharp(bytes).metadata();
                        // The JS server writes the 1-channel mask through sharp, which stores it as an 8-bit RGB PNG
                        assert.deepEqual([meta.format, meta.width, meta.height], ['png', 768, 576], `${kind}: ${JSON.stringify([meta.format, meta.width, meta.height, meta.channels, meta.space])}`);
                        assert.ok([1, 3].includes(meta.channels));
                        if (meta.channels === 3) {
                            const px = await sharp(bytes).raw().toBuffer();
                            for (let i = 0; i < px.length; i += 3 * 97) assert.ok(px[i] === px[i + 1] && px[i] === px[i + 2], 'grey');
                        }
                    }
                }
                assert.equal((await b.request(`/api/assets/${photo.id}/masks/faces`)).status, 404);
                assert.equal((await b.request(`/api/assets/${photo.id}/masks/info.json`)).status, 404);
                assert.equal((await b.request('/api/assets/not-a-uuid/masks/sky.png')).status, 400);
                assert.equal((await b.request('/api/assets/00000000-0000-4000-8000-000000000000/masks/sky.png')).status, 404);
                assert.equal((await browser().request(`/api/assets/${photo.id}/masks/sky.png`)).status, 401);
                const token = [...fake.tokens].at(-1);
                const mobile = await fetch(`${server.local}/api/mobile/assets/${photo.id}/masks/sky.png`, { headers: { authorization: `Bearer ${token}` } });
                assert.equal(mobile.status, 200);
                const info = await fetch(`${server.local}/api/mobile/assets/${photo.id}/masks`, { headers: { authorization: `Bearer ${token}` } });
                assert.equal(info.status, 200);
                assert.equal((await info.json()).width, 768);
            },
        },
        {
            name: 'saving with Sky, Color focus and Blur renders with the masks', maps: 'edits.js save with tools (new)',
            async run({ state: { b, photo, dir }, fake }) {
                const job = await b.save(photo.id, { recipe: TOOLS_RECIPE });
                assert.equal(job.status, 'done', job.error);
                const bytes = fake.uploads.get(job.result.renderedAssetId);
                const meta = await sharp(bytes).metadata();
                assert.deepEqual([meta.width, meta.height], [1600, 1200]);
                writeFileSync(path.join(dir, 'tools.jpg'), bytes);
                const without = await b.save(photo.id, { recipe: { adjust: { contrast: 0.1 } } });
                const plain = await sharp(fake.uploads.get(without.result.renderedAssetId)).raw().toBuffer();
                const tooled = await sharp(bytes).raw().toBuffer();
                let diff = 0;
                for (let i = 0; i < plain.length; i++) diff += Math.abs(plain[i] - tooled[i]);
                assert.ok(diff / plain.length > 2, 'the tools change the picture');
            },
        },
    ],
};
