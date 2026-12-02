// Edit suggestions for new uploads, prepared in the background.
// For each photo: try your learned looks, per-photo Enhance/Dynamic and Straighten (alone
// and combined), keep only candidates the grader says improve the photo, rank them with
// your learner, and store the best one or two with before/after previews.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { randomUUID } from 'node:crypto';
import sharp from 'sharp';
import { autoRecipes, measure } from '../public/edit/auto.js';
import { FILTERS } from '../public/edit/filters.js';
import { detectTilt } from '../public/edit/horizon.js';
import { LEARNED_PRESETS, STRAIGHTEN } from '../public/edit/learned-presets.js';
import { applyTone, fromRGB, render, resize, toRGB8 } from '../public/edit/pipeline.js';
import { ADJUST_KEYS, describeRecipe, normalizeRecipe } from '../public/edit/recipe.js';
import { EDITS_KEY, RENDER_KEY } from './edits.js';
import { FEATURES, featuresOf, REWARDS } from './learn.js';

const FEATURES_NIGHT = FEATURES.indexOf('night');
import { pairKey } from './raw-pairs.js';

const WINDOWS = [
    [2 * 3600e3, '2 hours'], [24 * 3600e3, 'day'], [3 * 24 * 3600e3, '3 days'],
    [7 * 24 * 3600e3, 'week'], [28 * 24 * 3600e3, '4 weeks'],
];
const WORK_SIZE = 768;
const SUBJECT_HOURS = 3;
const KEEP = 2;
// Photos that got no suggestion and are offered for deletion instead. Screenshots, videos,
// edits and RAW halves (they go with their JPEG's stack) are never offered.
const CLEANUP_OUTCOMES = new Set(['no-improvement', 'screen']);

export function armPriors() {
    const priors = Object.fromEntries(LEARNED_PRESETS.map(p => [p.id, p.share]));
    priors.enhance = 0.2;
    priors.dynamic = 0.1;
    priors.neon = 0.08;
    priors.straighten = STRAIGHTEN.share;
    for (const p of LEARNED_PRESETS) priors[`straighten+${p.id}`] = Math.min(p.share, STRAIGHTEN.share);
    return priors;
}

function mergeAdjust(...parts) {
    const out = {};
    for (const part of parts) for (const [k, v] of Object.entries(part ?? {})) out[k] = Math.max(-1, Math.min(1, (out[k] ?? 0) + v));
    return out;
}

export function createSuggester({ db, immich, grader, learner, dataDir, rawService = null, log = console, now = Date.now }) {
    db.exec(`
        CREATE TABLE IF NOT EXISTS suggestions (
            id TEXT PRIMARY KEY, user_id TEXT NOT NULL, asset_id TEXT NOT NULL, uploaded_at INTEGER NOT NULL,
            computed_at INTEGER NOT NULL, status TEXT NOT NULL, arm TEXT, name TEXT, recipe TEXT, why TEXT,
            gain REAL, features TEXT, scores TEXT, shown_at INTEGER, rank INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS suggestions_user ON suggestions (user_id, status, uploaded_at);
        CREATE TABLE IF NOT EXISTS asset_embeddings (
            user_id TEXT NOT NULL, asset_id TEXT NOT NULL, embedding TEXT NOT NULL,
            PRIMARY KEY (user_id, asset_id)
        );
        CREATE TABLE IF NOT EXISTS suggestion_assets (
            user_id TEXT NOT NULL, asset_id TEXT NOT NULL, processed_at INTEGER NOT NULL, outcome TEXT,
            PRIMARY KEY (user_id, asset_id)
        );
        CREATE TABLE IF NOT EXISTS cleanup_candidates (
            user_id TEXT NOT NULL, asset_id TEXT NOT NULL, added_at INTEGER NOT NULL,
            status TEXT NOT NULL DEFAULT 'ready', notified_at INTEGER,
            PRIMARY KEY (user_id, asset_id)
        );
    `);
    for (const column of ['embedding TEXT', 'taken_at INTEGER', 'subject TEXT', 'subject_at INTEGER', 'notified_at INTEGER']) {
        try {
            db.exec(`ALTER TABLE suggestions ADD COLUMN ${column}`);
            // Suggestions from before notifications existed don't announce themselves
            if (column.startsWith('notified_at')) db.exec('UPDATE suggestions SET notified_at = computed_at');
        } catch {
            // column exists already
        }
    }
    const q = {
        setEmbedding: db.prepare('UPDATE suggestions SET embedding = ? WHERE id = ?'),
        assetEmbedding: db.prepare('SELECT embedding FROM asset_embeddings WHERE user_id = ? AND asset_id = ?'),
        saveAssetEmbedding: db.prepare('INSERT OR REPLACE INTO asset_embeddings (user_id, asset_id, embedding) VALUES (?, ?, ?)'),
        processed: db.prepare('SELECT 1 FROM suggestion_assets WHERE user_id = ? AND asset_id = ?'),
        markProcessed: db.prepare('INSERT OR REPLACE INTO suggestion_assets (user_id, asset_id, processed_at, outcome) VALUES (?, ?, ?, ?)'),
        insert: db.prepare(`INSERT INTO suggestions (id, user_id, asset_id, uploaded_at, computed_at, status, arm, name, recipe, why, gain, features, scores, rank)
            VALUES (?, ?, ?, ?, ?, 'ready', ?, ?, ?, ?, ?, ?, ?, ?)`),
        ready: db.prepare("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready' AND uploaded_at >= ? ORDER BY rank, gain DESC, uploaded_at DESC"),
        // Only suggestions whose subject is known are shown, so "Apply" is instant
        shownReady: db.prepare("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready' AND subject_at IS NOT NULL AND uploaded_at >= ? ORDER BY rank, gain DESC, uploaded_at DESC"),
        pendingSubjects: db.prepare("SELECT id FROM suggestions WHERE user_id = ? AND status = 'ready' AND subject_at IS NULL"),
        setSubject: db.prepare('UPDATE suggestions SET subject = ?, subject_at = ?, taken_at = ? WHERE id = ?'),
        // A newly scored photo may belong to the subject of suggestions taken around the same time
        staleSubjects: db.prepare("UPDATE suggestions SET subject_at = NULL WHERE user_id = ? AND status = 'ready' AND (taken_at IS NULL OR ABS(taken_at - ?) <= ?)"),
        setTakenAt: db.prepare('UPDATE suggestions SET taken_at = ? WHERE id = ?'),
        get: db.prepare('SELECT * FROM suggestions WHERE id = ? AND user_id = ?'),
        setStatus: db.prepare('UPDATE suggestions SET status = ? WHERE id = ?'),
        setStatusIfReady: db.prepare("UPDATE suggestions SET status = ? WHERE id = ? AND status = 'ready'"),
        siblings: db.prepare("UPDATE suggestions SET status = 'superseded' WHERE user_id = ? AND asset_id = ? AND id != ? AND status = 'ready'"),
        shown: db.prepare('UPDATE suggestions SET shown_at = ? WHERE id = ? AND shown_at IS NULL'),
        stale: db.prepare("SELECT * FROM suggestions WHERE status = 'ready' AND shown_at IS NOT NULL AND shown_at < ?"),
        forAsset: db.prepare("SELECT * FROM suggestions WHERE user_id = ? AND asset_id = ? AND status IN ('ready', 'applying')"),
        unnotified: db.prepare("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready' AND subject_at IS NOT NULL AND notified_at IS NULL"),
        setNotified: db.prepare('UPDATE suggestions SET notified_at = ? WHERE id = ?'),
        addCleanup: db.prepare("INSERT OR IGNORE INTO cleanup_candidates (user_id, asset_id, added_at) VALUES (?, ?, ?)"),
        cleanupReady: db.prepare("SELECT asset_id FROM cleanup_candidates WHERE user_id = ? AND status = 'ready' ORDER BY added_at DESC, asset_id"),
        // With the time each one was processed: the notification waits for the oldest
        cleanupUnnotified: db.prepare(`SELECT c.asset_id, s.processed_at FROM cleanup_candidates c
            LEFT JOIN suggestion_assets s ON s.user_id = c.user_id AND s.asset_id = c.asset_id
            WHERE c.user_id = ? AND c.status = 'ready' AND c.notified_at IS NULL`),
        cleanupNotified: db.prepare('UPDATE cleanup_candidates SET notified_at = ? WHERE user_id = ? AND asset_id = ?'),
        cleanupStatus: db.prepare("UPDATE cleanup_candidates SET status = ? WHERE user_id = ? AND asset_id = ? AND status = 'ready'"),
        readySince: db.prepare("SELECT * FROM suggestions WHERE user_id = ? AND status = 'ready' AND uploaded_at >= ?"),
        appliedSubjects: db.prepare("SELECT subject FROM suggestions WHERE user_id = ? AND status IN ('applying', 'applied') AND subject IS NOT NULL AND uploaded_at >= ?"),
    };
    const previewDir = path.join(dataDir === ':memory:' ? path.join(process.cwd(), 'data') : dataDir, 'suggestions');
    mkdirSync(previewDir, { recursive: true });
    const previewFile = (id, which) => path.join(previewDir, `${id}-${which}.jpg`);
    const dropPreviews = (id) => {
        rmSync(previewFile(id, 'before'), { force: true });
        rmSync(previewFile(id, 'after'), { force: true });
    };

    async function loadPreview(auth, assetId) {
        const response = await immich.media(auth, assetId, 'preview');
        if (!response.ok) throw new Error(`preview ${response.status}`);
        const bytes = Buffer.from(await response.arrayBuffer());
        const { data, info } = await sharp(bytes).autoOrient().removeAlpha().resize({ width: 1440, height: 1440, fit: 'inside', withoutEnlargement: true }).raw().toBuffer({ resolveWithObject: true });
        return fromRGB(data, info.width, info.height);
    }

    async function writeJpeg(img, file) {
        await sharp(Buffer.from(toRGB8(img).buffer), { raw: { width: img.width, height: img.height, channels: 3 } }).jpeg({ quality: 85 }).toFile(file);
    }

    function candidateRecipes(stats, tilt, userId, x, base = {}) {
        const offsets = learner.strengthOffsets(userId, x);
        const list = [];
        const autos = autoRecipes(stats);
        list.push({ arm: 'enhance', name: 'Enhance', recipe: { adjust: autos.enhance.adjust } });
        list.push({ arm: 'dynamic', name: 'Dynamic', recipe: { adjust: autos.dynamic.adjust } });
        // Neon night: teal shadows, magenta highlights, deep blues (offered for city/night scenes)
        if ((x[FEATURES_NIGHT] ?? 0) || (base.night ?? 0) > 0.5 || stats.p50 < 0.3) list.push({ arm: 'neon', name: 'Neon night', recipe: { filter: { id: 'neon', strength: 1 } } });
        for (const p of LEARNED_PRESETS) {
            const adjust = mergeAdjust(p.recipe.adjust, Object.fromEntries(Object.entries(offsets).filter(([k]) => k in (p.recipe.adjust ?? {}))));
            list.push({ arm: p.id, name: p.name, recipe: { adjust, filter: p.recipe.filter ?? { id: 'none', strength: 1 } }, mono: p.recipe.adjust.saturation === -1 || FILTERS[p.recipe.filter?.id]?.mono });
        }
        return list.map(c => ({ ...c, recipe: normalizeRecipe(c.recipe) }));
    }

    async function process(userId, auth, assetId) {
        if (q.processed.get(userId, assetId)) return 'done-before';
        const asset = await immich.asset(auth, assetId);
        const skip = (outcome) => {
            q.markProcessed.run(userId, assetId, now(), outcome);
            // A photo nothing could improve (or a photo of a screen) is offered for deletion
            if (CLEANUP_OUTCOMES.has(outcome)) q.addCleanup.run(userId, assetId, new Date(asset.createdAt ?? asset.fileCreatedAt).getTime() || now());
            return outcome;
        };
        if (asset.type !== 'IMAGE' || asset.isTrashed) return skip('not-a-photo');
        if (/\.dng$/i.test(asset.originalFileName ?? '') && pairKey(asset.originalFileName)?.part === 'raw') return skip('raw-half');
        const meta = await immich.metadata(auth, assetId);
        if (meta[RENDER_KEY] || meta[EDITS_KEY]) return skip('already-edited');
        // Screenshots and photos of screens aren't worth suggesting edits for
        if (/^(screenshot|screen_?shot|scr_)/i.test(asset.originalFileName ?? '') || (/png$/i.test(asset.originalMimeType ?? '') && !asset.exifInfo?.make)) return skip('screenshot');

        const full = await loadPreview(auth, assetId);
        const scale = Math.min(1, WORK_SIZE / Math.max(full.width, full.height));
        const work = resize(full, Math.round(full.width * scale), Math.round(full.height * scale));
        const stats = measure(work);
        const tilt = detectTilt(full);
        const base = await grader.score(work);
        // Every scored photo keeps its embedding, so it can join a subject later even
        // without a suggestion of its own
        if (base.embedding) q.saveAssetEmbedding.run(userId, assetId, JSON.stringify(base.embedding));
        const takenAt = new Date(asset.fileCreatedAt).getTime();
        if (Number.isFinite(takenAt)) q.staleSubjects.run(userId, takenAt, SUBJECT_HOURS * 3600e3);
        if (base.screen > 0.6) return skip('screen');
        const x = featuresOf({ stats, base, tilt });

        // 1. Looks on the photo as it is
        const looks = [];
        for (const c of candidateRecipes(stats, tilt, userId, x, base)) {
            const img = applyTone({ ...work, data: Float32Array.from(work.data) }, c.recipe);
            const s = await grader.score(img);
            const verdict = grader.judge(base, s, { mono: c.mono });
            const personal = learner.preference(userId, Object.fromEntries(Object.keys(s).map(k => [k, s[k] - base[k]])));
            looks.push({ ...c, scores: s, verdict, gain: verdict.gain + personal });
        }

        if (globalThis.process.env.SUGGEST_DEBUG) {
            log.info?.(`Suggest ${assetId}: tilt ${JSON.stringify(tilt)} base aesthetic ${base.aesthetic.toFixed(2)} quality ${base.quality.toFixed(2)}`);
            for (const l of looks) log.info?.(`  ${l.arm}: gain ${l.gain.toFixed(3)} aesthetic ${l.verdict.aesthetic} prompts ${l.verdict.prompts} ${l.verdict.reasons.join('; ')}`);
        }
        // 2. Straighten, trusted from the horizon detector (CLIP can't judge levelness)
        const candidates = looks.filter(l => l.verdict.improved);
        const straightenOk = tilt.confidence >= 0.5 && Math.abs(tilt.angle) >= 0.4 && Math.abs(tilt.angle) <= STRAIGHTEN.maxAngle;
        if (straightenOk) {
            const geometry = { angle: tilt.angle };
            candidates.push({ arm: 'straighten', name: 'Straighten', recipe: normalizeRecipe({ geometry }), gain: 0.05 + tilt.confidence * 0.1 * Math.min(1, Math.abs(tilt.angle) / 2), scores: base, verdict: { improved: true, reasons: [] } });
            for (const look of candidates.filter(c => c.arm !== 'straighten' && c.arm !== 'enhance' && c.arm !== 'dynamic').slice(0, 3)) {
                candidates.push({
                    arm: `straighten+${look.arm}`, name: `Straighten + ${look.name}`,
                    recipe: normalizeRecipe({ ...look.recipe, geometry }), gain: look.gain + 0.08, scores: look.scores, verdict: look.verdict,
                });
            }
        }
        if (!candidates.length) return skip('no-improvement');

        // 3. Rank: grader gain plus what you tend to accept (Thompson sample = some exploration)
        const ranked = learner.rank(userId, candidates.map(c => c.arm), x);
        const byArm = Object.fromEntries(ranked.map(r => [r.arm, r]));
        const explore = Math.random() < 0.2;
        candidates.forEach(c => { c.rankScore = c.gain + 0.5 * (explore ? byArm[c.arm].sample : byArm[c.arm].expected); });
        candidates.sort((a, b) => b.rankScore - a.rankScore);
        const keep = candidates.slice(0, KEEP);

        const uploadedAt = new Date(asset.createdAt ?? asset.fileCreatedAt).getTime() || now();
        let i = 0;
        for (const c of keep) {
            const id = randomUUID();
            const why = explain(c, byArm[c.arm], tilt);
            const { embedding: _a, ...candidateScores } = c.scores;
            const { embedding, ...baseScores } = base;
            q.insert.run(id, userId, assetId, uploadedAt, now(), c.arm, c.name, JSON.stringify(c.recipe), why, c.gain, JSON.stringify(x), JSON.stringify({ candidate: candidateScores, base: baseScores }), i++);
            if (embedding) q.setEmbedding.run(JSON.stringify(embedding), id);
            if (Number.isFinite(takenAt)) q.setTakenAt.run(takenAt, id);
            const previewSize = Math.min(1, 1024 / Math.max(full.width, full.height));
            const before = resize(full, Math.round(full.width * previewSize), Math.round(full.height * previewSize));
            await writeJpeg(before, previewFile(id, 'before'));
            await writeJpeg(render(before, c.recipe), previewFile(id, 'after'));
        }
        log.info?.(`Suggestions for ${assetId}: ${keep.map(c => `${c.arm} (${c.gain.toFixed(2)})`).join(', ')}`);
        return skip(`suggested:${keep.length}`);
    }

    function explain(c, ranked, tilt) {
        const parts = [];
        if (c.arm.startsWith('straighten')) parts.push(`the horizon is ${Math.abs(tilt.angle)}° off`);
        if (c.verdict?.aesthetic > 0) parts.push('it scores better on aesthetics and photo quality');
        const preset = LEARNED_PRESETS.find(p => c.arm.endsWith(p.id));
        if (preset) parts.push(`you used "${preset.name}" on ${Math.round(preset.share * 35)} of your edited photos`);
        if (ranked?.observations) parts.push(`learned from ${ranked.observations} earlier reactions`);
        return parts.join('; ');
    }

    // ---- Greeting ----

    // One suggestion per subject: photos whose CLIP embeddings are very close (the same dish,
    // building, view…) form a group; only its best candidate is shown. "Best" weighs how much
    // the edit improves the photo and how interesting the photo is in the first place, so a
    // good edit of a mundane shot loses to a good edit of a striking one.
    const SAME_SUBJECT = 0.88;
    const cosine = (a, b) => (a && b ? a.reduce((s, v, i) => s + v * b[i], 0) : 0);
    const similar = (a, b) => cosine(a, b) > SAME_SUBJECT;

    function bestPerSubject(rows) {
        const candidates = rows.map((row) => {
            const scores = JSON.parse(row.scores ?? '{}');
            const appeal = (scores.base?.aesthetic ?? 5) - 5;
            return { row, embedding: row.embedding ? JSON.parse(row.embedding) : null, value: row.gain + 0.35 * appeal };
        }).sort((a, b) => b.value - a.value);
        const kept = [];
        for (const c of candidates) {
            const sameSubject = kept.some(k => k.row.asset_id === c.row.asset_id
                || similar(k.embedding, c.embedding));
            if (!sameSubject) kept.push(c);
        }
        return new Map(kept.map(k => [k.row.asset_id, k.row]));
    }

    // The smallest window with at least 4 subjects to suggest for (else the widest that has any)
    function greeting(userId) {
        const t = now();
        const windows = WINDOWS.map(([ms, label]) => ({ perAsset: bestPerSubject(q.shownReady.all(userId, t - ms)), label }));
        const wanted = Math.min(4, windows.at(-1).perAsset.size);
        const chosen = wanted ? windows.find(w => w.perAsset.size >= wanted) : null;
        const cleanup = cleanupSummary(userId);
        if (!chosen) return { window: null, text: null, suggestions: [], cleanup };
        const items = [...chosen.perAsset.values()].slice(0, 5);
        for (const row of items) q.shown.run(t, row.id);
        return {
            window: chosen.label,
            text: `Based on your uploads in the last ${chosen.label}, here are some edits`,
            suggestions: items.map(row => ({
                id: row.id, assetId: row.asset_id, name: row.name, why: row.why,
                summary: describeRecipe(JSON.parse(row.recipe)), recipe: JSON.parse(row.recipe),
            })),
            cleanup,
        };
    }

    // ---- Cleanup: photos without a suggestion, offered for deletion as one card ----

    function cleanupSummary(userId) {
        const ids = q.cleanupReady.all(userId).map(r => r.asset_id);
        return ids.length ? { count: ids.length, previewIds: ids.slice(0, 4) } : null;
    }

    // The candidates still in the library (not trashed or deleted since); the rest drop out
    async function cleanupCandidates(userId, auth) {
        const ids = q.cleanupReady.all(userId).map(r => r.asset_id);
        const present = await Promise.all(ids.map(id => immich.asset(auth, id).then(a => !a.isTrashed, () => false)));
        ids.forEach((id, i) => { if (!present[i]) q.cleanupStatus.run('gone', userId, id); });
        return ids.filter((_, i) => present[i]);
    }

    // Moves the confirmed candidates to Immich's trash (with the rest of their stack: a RAW
    // twin); candidates the user unticked are kept and not offered again. A candidate whose
    // stack holds an edit (made after it was offered) is kept as well.
    async function applyCleanup(userId, auth, trashIds) {
        const asked = new Set(trashIds);
        const targets = new Set();
        const trashed = [];
        for (const { asset_id: id } of q.cleanupReady.all(userId)) {
            if (!asked.has(id)) {
                q.cleanupStatus.run('kept', userId, id);
                continue;
            }
            const asset = await immich.asset(auth, id).catch(() => null);
            if (!asset || asset.isTrashed) {
                q.cleanupStatus.run('gone', userId, id);
                continue;
            }
            const members = asset.stack?.id ? await stackMembers(auth, asset.stack.id) : [];
            const others = members.filter(m => m !== id);
            const metas = await Promise.all(others.map(m => immich.metadata(auth, m).catch(() => ({}))));
            if (metas.some(meta => meta[RENDER_KEY] || meta[EDITS_KEY])) {
                q.cleanupStatus.run('kept', userId, id);
                continue;
            }
            targets.add(id);
            for (const m of others) targets.add(m);
            trashed.push(id);
        }
        if (targets.size) await immich.trash(auth, [...targets]);
        for (const id of trashed) q.cleanupStatus.run('trashed', userId, id);
        retire(userId, [...targets]);
        return { trashed: trashed.length, assets: targets.size };
    }

    function dismissCleanup(userId) {
        for (const { asset_id: id } of q.cleanupReady.all(userId)) q.cleanupStatus.run('kept', userId, id);
    }

    // ---- Notifications ----

    // What is new since the last notification: one per subject card, plus one for the cleanup
    // card if it has new photos. `markNotified(pending)` once the notification went out.
    // `since`: when the oldest of them was processed (null when there is nothing new).
    function pendingNotification(userId) {
        const rows = q.unnotified.all(userId);
        const recent = rows.filter(r => r.uploaded_at >= now() - WINDOWS.at(-1)[0]);
        const cleanup = q.cleanupUnnotified.all(userId);
        const cleanupIds = cleanup.map(r => r.asset_id);
        const count = bestPerSubject(recent).size + (cleanupIds.length ? 1 : 0);
        const times = [...recent.map(r => r.computed_at), ...cleanup.map(r => r.processed_at ?? now())];
        return { count, since: count ? Math.min(...times) : null, suggestionIds: rows.map(r => r.id), cleanupIds };
    }

    function markNotified(userId, { suggestionIds, cleanupIds }) {
        const t = now();
        for (const id of suggestionIds) q.setNotified.run(t, id);
        for (const id of cleanupIds) q.cleanupNotified.run(t, userId, id);
    }

    // The subject of a suggestion: every other photo that shows the same thing — the user's
    // photos taken within a few hours of it (plus other suggestions of the last weeks) whose CLIP
    // embedding is very close. Photos taken close together need a little less similarity (the
    // same view with a different exposure). Stacks are listed member by member, as all of them
    // go to the trash; from the suggestion's own stack everything but earlier edits of it
    // is listed too (a RAW twin), so only the original and the new edit remain.
    // Computed in the background (prepareSubjects); missing embeddings come from Immich's preview.
    const NEAR_SUBJECT = 0.82;

    async function embeddingOf(userId, auth, assetId) {
        const cached = q.assetEmbedding.get(userId, assetId);
        if (cached) return JSON.parse(cached.embedding);
        const full = await loadPreview(auth, assetId);
        const scale = Math.min(1, WORK_SIZE / Math.max(full.width, full.height));
        const { embedding } = await grader.score(resize(full, Math.round(full.width * scale), Math.round(full.height * scale)));
        if (!embedding) return null;
        q.saveAssetEmbedding.run(userId, assetId, JSON.stringify(embedding));
        return embedding;
    }

    async function stackMembers(auth, stackId) {
        const stack = await immich.stack(auth, stackId).catch(() => null);
        return (stack?.assets ?? []).map(a => a.id);
    }

    async function computeSubject(userId, auth, row) {
        const chosen = await immich.asset(auth, row.asset_id);
        const takenAt = new Date(chosen.fileCreatedAt).getTime();
        const embedding = row.embedding ? JSON.parse(row.embedding) : await embeddingOf(userId, auth, row.asset_id).catch(() => null);
        // A well-matched RAW twin is kept as the original; the camera JPEG stays with it (the
        // RAW takes its fine detail from it)
        const raw = rawService ? await rawService.sourceFor(auth, chosen).catch((error) => {
            log.warn(`RAW match for ${row.asset_id} failed: ${error.message}`);
            return null;
        }) : null;
        const keep = raw?.rawId ?? row.asset_id;
        const ids = [];
        const seen = new Set([row.asset_id, keep]);
        // The suggestion's own stack: other non-edits (a RAW twin not kept) go, earlier edits stay
        if (chosen.stack?.id) {
            for (const id of await stackMembers(auth, chosen.stack.id)) {
                if (seen.has(id)) continue;
                seen.add(id);
                const meta = await immich.metadata(auth, id).catch(() => ({}));
                if (meta[RENDER_KEY]?.originalId === row.asset_id) continue;
                ids.push(id);
            }
        }
        if (!embedding) return { ids, keep, takenAt };
        const candidates = new Set(q.ready.all(userId, now() - WINDOWS.at(-1)[0]).map(r => r.asset_id));
        if (Number.isFinite(takenAt)) {
            for (let page = 1; page && page <= 5; ) {
                const { items, nextPage } = await immich.searchMetadata(auth, {
                    type: 'IMAGE', size: 200, page,
                    takenAfter: new Date(takenAt - SUBJECT_HOURS * 3600e3).toISOString(),
                    takenBefore: new Date(takenAt + SUBJECT_HOURS * 3600e3).toISOString(),
                });
                for (const item of items) if (!item.ownerId || item.ownerId === userId) candidates.add(item.id);
                page = nextPage ? Number(nextPage) : null;
            }
        }
        const scores = [];
        for (const assetId of candidates) {
            if (seen.has(assetId)) continue;
            const asset = await immich.asset(auth, assetId).catch(() => null);
            if (!asset || asset.isTrashed || asset.type !== 'IMAGE') continue;
            if (asset.ownerId && asset.ownerId !== userId) continue;
            // Stacks are judged by their primary; RAW halves by their JPEG
            if (asset.stack?.primaryAssetId && asset.stack.primaryAssetId !== assetId) continue;
            if (/\.dng$/i.test(asset.originalFileName ?? '') && pairKey(asset.originalFileName)?.part === 'raw') continue;
            const other = await embeddingOf(userId, auth, assetId).catch((error) => {
                log.warn(`Embedding ${assetId} failed: ${error.message}`);
                return null;
            });
            const score = cosine(embedding, other);
            const near = Math.abs(new Date(asset.fileCreatedAt).getTime() - takenAt) <= SUBJECT_HOURS * 3600e3;
            const same = score > (near ? NEAR_SUBJECT : SAME_SUBJECT);
            scores.push(`${assetId.slice(0, 8)} ${score.toFixed(3)}${same ? ' ✓' : ''}`);
            if (!same) continue;
            const members = asset.stack?.id ? await stackMembers(auth, asset.stack.id) : [assetId];
            for (const id of members.includes(assetId) ? members : [assetId, ...members]) {
                if (seen.has(id)) continue;
                seen.add(id);
                ids.push(id);
            }
        }
        log.info?.(`Subject of ${row.asset_id}${keep !== row.asset_id ? ' (keeps the RAW)' : ''}: ${scores.join(', ') || 'no candidates'}`);
        return { ids, keep, takenAt };
    }

    async function prepareSubject(userId, auth, id) {
        const row = q.get.get(id, userId);
        if (!row) return [];
        const { ids, keep, takenAt } = await computeSubject(userId, auth, row);
        q.setSubject.run(JSON.stringify({ ids, keep }), now(), Number.isFinite(takenAt) ? takenAt : null, row.id);
        return { ids, keep };
    }

    // Background step: subjects of all suggestions not shown yet (or touched by new photos)
    async function prepareSubjects(userId, auth) {
        let done = 0;
        for (const { id } of q.pendingSubjects.all(userId)) {
            await prepareSubject(userId, auth, id);
            done++;
        }
        return done;
    }

    // The stored subject { keep, ids }: `keep` is the photo that stays as the original (the
    // suggestion's photo or its RAW twin), `ids` go to the trash; computed now if the
    // background has not got to it
    async function subject(userId, auth, id) {
        const row = q.get.get(id, userId);
        if (!row) return { keep: null, ids: [] };
        if (row.subject_at === null || row.subject_at === undefined) return prepareSubject(userId, auth, id);
        return storedSubject(userId, id);
    }

    function storedSubject(userId, id) {
        const row = q.get.get(id, userId);
        if (!row?.subject) return { keep: row?.asset_id ?? null, ids: [] };
        const value = JSON.parse(row.subject);
        if (Array.isArray(value)) return { keep: row.asset_id, ids: value };
        // Subjects stored before the camera JPEG was kept with its RAW listed it for the trash
        return { ...value, ids: value.ids.filter(assetId => assetId !== row.asset_id) };
    }

    // Photos that went to the trash: their suggestions are no longer offered
    function retire(userId, assetIds) {
        for (const assetId of assetIds) {
            for (const row of q.forAsset.all(userId, assetId)) if (row.status === 'ready') q.setStatus.run('superseded', row.id);
            q.cleanupStatus.run('gone', userId, assetId);
        }
    }

    function preview(userId, id, which) {
        if (!q.get.get(id, userId) || !['before', 'after'].includes(which)) return null;
        try {
            return readFileSync(previewFile(id, which));
        } catch {
            return null;
        }
    }

    function get(userId, id) {
        const row = q.get.get(id, userId);
        return row ? { ...row, recipe: JSON.parse(row.recipe), features: JSON.parse(row.features), scores: JSON.parse(row.scores) } : null;
    }

    // ---- Feedback ----

    // What the learner gets from a dismissal: the arm was a "no" and the original beat the edit
    function recordDismissal(userId, row, extra = {}) {
        const pair = row.scores?.base && row.scores?.candidate ? { winner: row.scores.base, loser: row.scores.candidate } : undefined;
        learner.record(userId, { action: 'dismissed', arm: row.arm, assetId: row.asset_id, x: row.features, detail: { ...extra, pair } });
    }

    function dismiss(userId, id) {
        const row = get(userId, id);
        if (!row || row.status !== 'ready') return false;
        q.setStatus.run('dismissed', id);
        recordDismissal(userId, row);
        return true;
    }

    // Dismissing with the deletion dialog: the photos the suggestion was based on (its photo, a
    // RAW it keeps and the other photos of its subject) that the user left marked go to
    // Immich's trash; the ones unmarked stay. Only ids of the subject the server prepared are
    // accepted. The suggestion is gone either way: deleted (previews dropped) when its own photo
    // went to the trash, dismissed when it stayed. Other suggestions of trashed photos retire.
    async function dismissAndTrash(userId, auth, id, trashIds) {
        const row = get(userId, id);
        if (!row || row.status !== 'ready') return null;
        const { keep, ids } = storedSubject(userId, id);
        const allowed = new Set([row.asset_id, keep, ...ids].filter(Boolean));
        const asked = [...new Set(trashIds)].filter(assetId => allowed.has(assetId));
        const present = await Promise.all(asked.map(assetId => immich.asset(auth, assetId).then(a => !a.isTrashed, (error) => {
            if (error.name === 'ImmichUnauthorized') throw error;
            return false;
        })));
        const targets = asked.filter((_, i) => present[i]);
        if (targets.length) await immich.trash(auth, targets);
        const own = targets.includes(row.asset_id);
        q.setStatus.run(own ? 'deleted' : 'dismissed', id);
        if (own) dropPreviews(id);
        recordDismissal(userId, row, { trashed: targets.length, kept: allowed.size - targets.length });
        retire(userId, targets);
        return { trashed: targets.length, deleted: own };
    }

    // Photos deleted (or moved to the trash) outside the app: their suggestions are removed and
    // count as dismissed, so the learner learns from it what a manual dismissal would teach it.
    // Photos trashed because a suggestion of their subject was applied are not a "no": their
    // suggestions are just retired. Cleanup candidates that left the library drop out. Only a
    // definite answer from Immich (not found, or in the trash) counts; other errors change nothing.
    // The caller makes sure no save is running (a save may be trashing photos right now).
    async function sweepDeleted(userId, auth) {
        const since = now() - WINDOWS.at(-1)[0];
        const rows = q.readySince.all(userId, since);
        const cleanupIds = q.cleanupReady.all(userId).map(r => r.asset_id);
        const fromApplied = new Set();
        for (const { subject } of q.appliedSubjects.all(userId, since)) {
            const value = JSON.parse(subject);
            for (const id of Array.isArray(value) ? value : value.ids ?? []) fromApplied.add(id);
        }
        const gone = new Set();
        for (const id of new Set([...rows.map(r => r.asset_id), ...cleanupIds])) {
            const isGone = await immich.asset(auth, id).then(asset => Boolean(asset.isTrashed), (error) => {
                if (error.name === 'ImmichUnauthorized') throw error;
                // Immich answers 400 for an asset that does not exist (or is not yours)
                return error.status === 404 || error.status === 400;
            });
            if (isGone) gone.add(id);
        }
        const result = { dismissed: 0, retired: 0, cleanup: 0 };
        for (const row of rows) {
            if (!gone.has(row.asset_id)) continue;
            // Only rows still ready: a dismissal may have handled them while Immich was asked
            if (fromApplied.has(row.asset_id)) {
                if (q.setStatusIfReady.run('superseded', row.id).changes) result.retired++;
                continue;
            }
            if (!q.setStatusIfReady.run('deleted', row.id).changes) continue;
            dropPreviews(row.id);
            recordDismissal(userId, { ...row, features: JSON.parse(row.features), scores: JSON.parse(row.scores) }, { implicit: 'photo-deleted' });
            result.dismissed++;
        }
        for (const id of cleanupIds) {
            if (gone.has(id)) {
                q.cleanupStatus.run('gone', userId, id);
                result.cleanup++;
            }
        }
        if (result.dismissed || result.retired || result.cleanup) log.info?.(`Deleted photos for ${userId}: ${result.dismissed} suggestions dismissed, ${result.retired} retired, ${result.cleanup} cleanup candidates dropped`);
        return result;
    }

    // Called when a save from a suggestion finished; `finalRecipe` may differ (tweaked)
    function accepted(userId, id, finalRecipe) {
        const row = get(userId, id);
        if (!row) return;
        q.setStatus.run('applied', id);
        q.siblings.run(userId, row.asset_id, id);
        const suggested = normalizeRecipe(row.recipe);
        const final = normalizeRecipe(finalRecipe);
        const delta = Object.fromEntries(ADJUST_KEYS.map(k => [k, final.adjust[k] - suggested.adjust[k]]).filter(([, v]) => Math.abs(v) >= 0.02));
        const tweaked = Object.keys(delta).length > 0 || JSON.stringify(final.geometry) !== JSON.stringify(suggested.geometry) || final.filter.id !== suggested.filter.id;
        learner.record(userId, { action: tweaked ? 'tweaked' : 'applied', arm: row.arm, assetId: row.asset_id, x: row.features, detail: { delta: tweaked ? delta : null, pair: { winner: row.scores.candidate, loser: row.scores.base } } });
    }

    // Your own edit of a photo we had suggestions for (or not): which arms were close?
    function manualEdit(userId, assetId, recipe) {
        q.cleanupStatus.run('kept', userId, assetId); // edited: worth keeping after all
        const rows = q.forAsset.all(userId, assetId);
        const final = normalizeRecipe(recipe);
        for (const row of rows) {
            const s = normalizeRecipe(JSON.parse(row.recipe));
            const distance = ADJUST_KEYS.reduce((sum, k) => sum + Math.abs(final.adjust[k] - s.adjust[k]), 0) + (final.filter.id === s.filter.id ? 0 : 0.5) + Math.abs(final.geometry.angle - s.geometry.angle) / 4;
            const similar = distance < 0.8;
            q.setStatus.run(similar ? 'applied' : 'superseded', row.id);
            learner.record(userId, { action: similar ? 'similarManual' : 'unrelatedManual', arm: row.arm, assetId, x: JSON.parse(row.features), reward: similar ? REWARDS.similarManual : REWARDS.unrelatedManual });
        }
    }

    function discardedVersion(userId, assetId, edit) {
        if (edit?.source !== 'suggestion') return;
        learner.record(userId, { action: 'discarded', assetId, arm: null, detail: { editId: edit.editId } });
    }

    // Seen in the greeting for 7 days without a reaction: a weak "no"
    function expire() {
        for (const row of q.stale.all(now() - 7 * 24 * 3600e3)) {
            q.setStatus.run('ignored', row.id);
            learner.record(row.user_id, { action: 'ignored', arm: row.arm, assetId: row.asset_id, x: JSON.parse(row.features) });
        }
    }

    function forget(userId, assetId) {
        for (const row of q.forAsset.all(userId, assetId)) dropPreviews(row.id);
    }

    function forAsset(userId, assetId) {
        return q.forAsset.all(userId, assetId).filter(r => r.status === 'ready').sort((a, b) => a.rank - b.rank)
            .map(row => ({ id: row.id, assetId: row.asset_id, name: row.name, why: row.why, recipe: JSON.parse(row.recipe), summary: describeRecipe(JSON.parse(row.recipe)) }));
    }

    return {
        process, greeting, subject, storedSubject, prepareSubjects, retire, preview, get, forAsset, dismiss, dismissAndTrash, accepted, manualEdit, discardedVersion, expire, forget,
        cleanupCandidates, applyCleanup, dismissCleanup, pendingNotification, markNotified, sweepDeleted,
        setStatus: (id, s) => q.setStatus.run(s, id),
    };
}
