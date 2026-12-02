import path from 'node:path';
import { createHash, randomBytes, timingSafeEqual } from 'node:crypto';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';
import express from 'express';
import { ImmichUnauthorized, MEDIA_SIZES } from './immich.js';
import { SESSION_IDLE_MS } from './sessions.js';
import { appPage, editorPage, messagePage } from './views.js';

const PUBLIC_DIR = path.join(path.dirname(fileURLToPath(import.meta.url)), '..', 'public');
const SESSION_COOKIE = 'ep_session';
const LOGIN_COOKIE = 'ep_login';
const LOGIN_COOKIE_MAX_AGE_MS = 10 * 60 * 1000;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const MONTH = /^\d{4}-(0[1-9]|1[0-2])$/;

export function safeReturnPath(value) {
    return typeof value === 'string' && value.startsWith('/') && !value.startsWith('//') && !value.includes('\\') ? value : '/';
}

function parseCookies(header = '') {
    const cookies = {};
    for (const part of header.split(';')) {
        const index = part.indexOf('=');
        if (index <= 0) continue;
        try {
            cookies[part.slice(0, index).trim()] = decodeURIComponent(part.slice(index + 1).trim());
        } catch {
            // Ignore cookies that are not ours and not URI-encoded
        }
    }
    return cookies;
}

function sameToken(a, b) {
    const left = Buffer.from(String(a));
    const right = Buffer.from(String(b));
    return left.length === right.length && timingSafeEqual(left, right);
}

export function createApp({ config, store, immich, editor = null, background = null, suggester = null, maskStore = null, rawService = null, log = console }) {
    const app = express();
    const secure = config.baseUrl.startsWith('https://');
    const sessionCookieOptions = { httpOnly: true, secure, sameSite: 'lax', path: '/' };
    const loginCookieOptions = { httpOnly: true, secure, sameSite: 'lax', path: '/auth' };
    const redirectUri = `${config.baseUrl}/auth/callback`;

    app.disable('x-powered-by');
    app.set('trust proxy', true);

    app.use((req, res, next) => {
        res.set({
            'Content-Security-Policy': "default-src 'self'; img-src 'self' data:; style-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
            'X-Content-Type-Options': 'nosniff',
            'Referrer-Policy': 'same-origin',
        });
        next();
    });

    app.get('/healthz', (req, res) => res.type('text').send('ok'));
    // Revalidate on every load (cheap 304s), so a deploy never leaves stale editor code behind
    app.use('/static', express.static(PUBLIC_DIR, { maxAge: 0 }));

    // Sessions from before background work existed (or before a fresh data volume) never
    // went through the sign-in hook: set it up on their first request instead. Users who
    // turned it off keep their row and stay off. Retried at most every 10 minutes on failure.
    const enrolling = new Map(); // userId → time of the last attempt
    function enrollExisting(session) {
        if (!background || background.knows(session.userId)) return;
        const last = enrolling.get(session.userId);
        if (last && Date.now() - last < 10 * 60 * 1000) return;
        enrolling.set(session.userId, Date.now());
        background.ensureUser(session.token, session.userId)
            .then(() => enrolling.delete(session.userId))
            .catch(error => log.warn(`Background setup for existing session failed: ${error.message}`));
    }

    app.use((req, res, next) => {
        req.cookies = parseCookies(req.headers.cookie);
        req.session = store.getSession(req.cookies[SESSION_COOKIE]);
        if (req.session) enrollExisting(req.session);
        // HTML and JSON are per user; media sets its own private caching
        if (!req.path.startsWith('/media/')) res.set('Cache-Control', 'private, no-store');
        next();
    });

    // Immich's workflow webhook (server-to-server, so no Origin header): only a per-user secret
    app.post('/hooks/immich/:userId', express.json({ limit: '1mb' }), (req, res) => {
        if (!background || !background.verifyWebhook(req.params.userId, req.get('x-editor-photos-secret'))) return res.status(403).json({ error: 'forbidden' });
        background.onWebhook(req.params.userId, req.body);
        res.status(202).json({ ok: true });
    });

    // ---- Mobile API (the Immich app fork): authenticated with the app's own Immich token ----
    const mobileTokens = new Map(); // sha256(token) → { userId, until }
    const mobileAuth = async (req, res, next) => {
        const token = /^Bearer (.+)$/.exec(req.get('authorization') || '')?.[1];
        if (!token) return res.status(401).json({ error: 'token_required' });
        const key = createHash('sha256').update(token).digest('hex');
        const cached = mobileTokens.get(key);
        try {
            if (!cached || cached.until < Date.now()) {
                const me = await immich.me(token);
                mobileTokens.set(key, { userId: me.id, until: Date.now() + 5 * 60 * 1000 });
                if (mobileTokens.size > 1000) mobileTokens.delete(mobileTokens.keys().next().value);
            }
        } catch (error) {
            mobileTokens.delete(key);
            return res.status(error.name === 'ImmichUnauthorized' ? 401 : 502).json({ error: 'invalid_token' });
        }
        req.mobile = { token, userId: mobileTokens.get(key).userId };
        res.set('Cache-Control', 'private, no-store');
        next();
    };
    app.get('/api/mobile/info', (req, res) => res.json({ service: 'editor-photos', apiVersion: 1, features: ['suggestions', 'masks', 'feedback'] }));
    app.get('/api/mobile/suggestions', mobileAuth, (req, res) => {
        const greeting = suggester ? suggester.greeting(req.mobile.userId) : { suggestions: [] };
        res.json(greeting);
    });
    app.get('/api/mobile/suggestions/:id/:which', mobileAuth, (req, res) => {
        if (!['before', 'after'].includes(req.params.which)) return res.status(404).json({ error: 'not_found' });
        const bytes = suggester?.preview(req.mobile.userId, req.params.id, req.params.which);
        if (!bytes) return res.status(404).json({ error: 'not_found' });
        res.set('Cache-Control', 'private, max-age=86400').type('image/jpeg').send(bytes);
    });
    app.post('/api/mobile/suggestions/:id/feedback', express.json({ limit: '256kb' }), mobileAuth, (req, res) => {
        const action = req.body?.action;
        const row = suggester?.get(req.mobile.userId, req.params.id);
        if (!row) return res.status(404).json({ error: 'not_found' });
        if (action === 'dismissed') suggester.dismiss(req.mobile.userId, row.id);
        else if (action === 'applied' || action === 'tweaked') suggester.accepted(req.mobile.userId, row.id, action === 'tweaked' && req.body?.recipe ? req.body.recipe : row.recipe);
        else return res.status(400).json({ error: 'invalid_action' });
        res.json({ ok: true });
    });
    app.get('/api/mobile/assets/:id/masks', mobileAuth, async (req, res, next) => {
        if (!UUID.test(req.params.id)) return res.status(400).json({ error: 'invalid_asset' });
        if (!maskStore) return res.status(503).json({ error: 'tools_unavailable' });
        try {
            res.json(await maskStore.info(req.mobile.token, req.params.id));
        } catch (error) {
            next(error);
        }
    });
    app.get('/api/mobile/assets/:id/masks/:kind', mobileAuth, async (req, res) => {
        if (!UUID.test(req.params.id)) return res.status(400).json({ error: 'invalid_asset' });
        // Cached masks are only served to users who can see the photo
        if (!(await immich.asset(req.mobile.token, req.params.id).then(() => true, () => false))) return res.status(404).json({ error: 'not_found' });
        const bytes = maskStore?.png(req.params.id, req.params.kind.replace(/\.png$/, ''));
        if (!bytes) return res.status(404).json({ error: 'not_found' });
        res.set('Cache-Control', 'private, max-age=86400').type('image/png').send(bytes);
    });

    // State-changing requests must come from our own pages
    app.use((req, res, next) => {
        if (['GET', 'HEAD', 'OPTIONS'].includes(req.method)) return next();
        if (req.get('origin') !== config.baseUrl) return res.status(403).type('text').send('Cross-origin request refused');
        next();
    });

    const endSession = (req, res) => {
        store.deleteSession(req.cookies[SESSION_COOKIE]);
        res.clearCookie(SESSION_COOKIE, sessionCookieOptions);
    };

    const page = (res, status, view) => res.status(status).type('html').send(view);

    const requireSession = (req, res, next) => {
        if (req.session) return next();
        res.status(401).json({ error: 'signed_out' });
    };

    // An Immich 401 means the Immich session ended (sign-out elsewhere, expiry, revocation)
    const asUser = handler => async (req, res, next) => {
        try {
            await handler(req, res);
        } catch (error) {
            if (error instanceof ImmichUnauthorized) {
                endSession(req, res);
                if (!res.headersSent) res.status(401).json({ error: 'signed_out' });
                return;
            }
            next(error);
        }
    };

    const jsonBody = express.json({ limit: '256kb' });
    const editorRoute = handler => asUser(async (req, res) => {
        if (!editor) return res.status(503).json({ error: 'editor_unavailable' });
        try {
            await handler(req, res);
        } catch (error) {
            if (error.status && error.status < 500) return res.status(error.status).json({ error: error.message });
            throw error;
        }
    });
    const assetParam = (req, res) => {
        if (UUID.test(req.params.id)) return req.params.id;
        res.status(400).json({ error: 'invalid_asset' });
        return null;
    };

    app.get('/', (req, res) => {
        if (!req.session) return res.redirect(302, '/auth/login');
        page(res, 200, appPage({ name: req.session.name }));
    });

    app.get('/signed-out', (req, res) => {
        if (req.session) return res.redirect(302, '/');
        page(res, 200, messagePage({
            title: 'Signed out',
            message: 'You are signed out of Photos.',
            action: { href: '/auth/login', label: 'Sign in again' },
        }));
    });

    app.get('/auth/login', async (req, res, next) => {
        try {
            const state = randomBytes(24).toString('base64url');
            const verifier = randomBytes(32).toString('base64url');
            const codeChallenge = createHash('sha256').update(verifier).digest('base64url');
            const url = await immich.authorize({ redirectUri, state, codeChallenge });
            store.saveLoginState(state, { verifier, returnTo: safeReturnPath(req.query.return) });
            res.cookie(LOGIN_COOKIE, state, { ...loginCookieOptions, maxAge: LOGIN_COOKIE_MAX_AGE_MS });
            res.redirect(302, url);
        } catch (error) {
            next(error);
        }
    });

    app.get('/auth/callback', async (req, res, next) => {
        const { state, error } = req.query;
        const expectedState = req.cookies[LOGIN_COOKIE];
        res.clearCookie(LOGIN_COOKIE, loginCookieOptions);
        const retry = { href: '/auth/login', label: 'Try again' };

        if (typeof error === 'string') {
            return page(res, 400, messagePage({ title: 'Sign-in failed', message: 'The sign-in was cancelled or refused.', action: retry }));
        }
        const login = typeof state === 'string' && expectedState && sameToken(state, expectedState) ? store.takeLoginState(state) : null;
        if (!login) {
            return page(res, 400, messagePage({ title: 'Sign-in expired', message: 'This sign-in link is invalid or has expired.', action: retry }));
        }

        try {
            const result = await immich.callback({
                url: config.baseUrl + req.originalUrl,
                state,
                codeVerifier: login.verifier,
                userAgent: req.get('user-agent'),
            });
            const cookie = store.createSession({ token: result.accessToken, userId: result.userId, name: result.name });
            // Set up (or check) the background API key without delaying the sign-in
            background?.ensureUser(result.accessToken, result.userId).catch(error => log.warn(`Background setup failed: ${error.message}`));
            res.cookie(SESSION_COOKIE, cookie, { ...sessionCookieOptions, maxAge: SESSION_IDLE_MS });
            res.redirect(303, login.returnTo);
        } catch (callbackError) {
            if (callbackError.status >= 400 && callbackError.status < 500) {
                log.warn(`Immich refused a sign-in: ${callbackError.message}`);
                return page(res, 403, messagePage({
                    title: 'Sign-in refused',
                    message: 'Immich did not accept this account. Ask the administrator to create or link your Immich user.',
                    action: retry,
                }));
            }
            next(callbackError);
        }
    });

    app.post('/auth/logout', async (req, res) => {
        if (req.session) {
            try {
                await immich.logout(req.session.token);
            } catch (error) {
                if (!(error instanceof ImmichUnauthorized)) log.warn(`Immich sign-out failed: ${error.message}`);
            }
        }
        endSession(req, res);
        res.redirect(303, '/signed-out');
    });

    app.get('/api/background', requireSession, (req, res) => {
        res.json(background ? background.status(req.session.userId) : { enabled: false });
    });

    app.post('/background/unstack-raw', requireSession, asUser(async (req, res) => {
        const undone = background ? await background.unstackRawPairs(req.session.token, req.session.userId) : 0;
        page(res, 200, messagePage({ title: 'RAW pairs unstacked', message: `${undone} RAW+JPEG stacks created by this app were removed. New pairs are no longer stacked until you turn background work on again.`, action: { href: '/', label: 'Back to photos' } }));
        await background?.disableUser(req.session.token, req.session.userId);
    }));

    app.post('/background/stop', requireSession, asUser(async (req, res) => {
        await background?.disableUser(req.session.token, req.session.userId);
        page(res, 200, messagePage({ title: 'Background work stopped', message: 'The app deleted its Immich API key and upload webhook. Signing in again turns it back on.', action: { href: '/', label: 'Back to photos' } }));
    }));

    // ---- Suggestions ----

    app.get('/api/suggestions', requireSession, (req, res) => {
        if (!suggester) return res.json({ suggestions: [] });
        if (typeof req.query.asset === 'string' && UUID.test(req.query.asset)) return res.json({ suggestions: suggester.forAsset(req.session.userId, req.query.asset) });
        res.json(suggester.greeting(req.session.userId));
    });

    app.get('/api/suggestions/:id', requireSession, (req, res) => {
        const row = suggester?.get(req.session.userId, req.params.id);
        if (!row) return res.status(404).json({ error: 'not_found' });
        res.json({ id: row.id, assetId: row.asset_id, name: row.name, why: row.why, recipe: row.recipe, status: row.status });
    });

    app.get('/api/suggestions/:id/:which', requireSession, (req, res, next) => {
        if (!['before', 'after'].includes(req.params.which)) return next();
        const bytes = suggester?.preview(req.session.userId, req.params.id, req.params.which);
        if (!bytes) return res.status(404).json({ error: 'not_found' });
        res.set('Cache-Control', 'private, max-age=86400').type('image/jpeg').send(bytes);
    });

    // The other photos of this suggestion's subject (prepared in the background, see
    // suggester.subject), minus any that left the library since
    app.get('/api/suggestions/:id/subject', requireSession, asUser(async (req, res) => {
        const row = suggester?.get(req.session.userId, req.params.id);
        if (!row) return res.status(404).json({ error: 'not_found' });
        const { keep, ids } = await suggester.subject(req.session.userId, req.session.token, row.id);
        const present = await Promise.all(ids.map(id => immich.asset(req.session.token, id).then(a => !a.isTrashed, () => false)));
        res.json({ assetId: keep ?? row.asset_id, keepsRaw: Boolean(keep && keep !== row.asset_id), others: ids.filter((_, i) => present[i]) });
    }));

    // `trashSubject`: the photos of the same subject the user confirmed to trash; only ids
    // of the subject the server prepared for this suggestion are accepted
    app.post('/api/suggestions/:id/apply', requireSession, jsonBody, editorRoute(async (req, res) => {
        const row = suggester?.get(req.session.userId, req.params.id);
        if (!row || row.status !== 'ready') return res.status(404).json({ error: 'not_found' });
        const userId = req.session.userId;
        const asked = Array.isArray(req.body?.trashSubject) ? new Set(req.body.trashSubject.filter(id => typeof id === 'string')) : new Set();
        const trash = asked.size ? suggester.storedSubject(userId, row.id).ids.filter(id => asked.has(id)) : [];
        suggester.setStatus(row.id, 'applying');
        const job = editor.startSave({
            token: req.session.token, userId, originalId: row.asset_id, recipe: row.recipe, source: 'suggestion', trash, keepRaw: true,
            onDone: (result) => {
                suggester.accepted(userId, row.id, row.recipe);
                if (result?.trashed?.length) suggester.retire(userId, result.trashed);
            },
        });
        res.status(202).json({ jobId: job.id });
    }));

    // `trash`: photos the suggestion was based on that the user chose to delete with it (see
    // suggester.dismissAndTrash); without it the suggestion is just dismissed
    app.post('/api/suggestions/:id/dismiss', requireSession, jsonBody, asUser(async (req, res) => {
        const trash = Array.isArray(req.body?.trash) ? req.body.trash.filter(id => typeof id === 'string' && UUID.test(id)) : [];
        if (!trash.length) {
            if (!suggester?.dismiss(req.session.userId, req.params.id)) return res.status(404).json({ error: 'not_found' });
            return res.json({ ok: true, trashed: 0 });
        }
        const result = await suggester?.dismissAndTrash(req.session.userId, req.session.token, req.params.id, trash);
        if (!result) return res.status(404).json({ error: 'not_found' });
        res.json({ ok: true, ...result });
    }));

    // The cleanup card: new photos that got no suggestion, offered for deletion. "Apply" shows
    // them all (still in the library) and trashes the ones the user leaves ticked; only
    // candidates the server offered are accepted.
    app.get('/api/cleanup', requireSession, asUser(async (req, res) => {
        if (!suggester) return res.json({ assetIds: [] });
        res.json({ assetIds: await suggester.cleanupCandidates(req.session.userId, req.session.token) });
    }));

    app.post('/api/cleanup/apply', requireSession, jsonBody, asUser(async (req, res) => {
        if (!suggester) return res.status(503).json({ error: 'unavailable' });
        const ids = Array.isArray(req.body?.trash) ? req.body.trash.filter(id => typeof id === 'string' && UUID.test(id)) : [];
        res.json(await suggester.applyCleanup(req.session.userId, req.session.token, ids));
    }));

    app.post('/api/cleanup/dismiss', requireSession, (req, res) => {
        suggester?.dismissCleanup(req.session.userId);
        res.json({ ok: true });
    });

    // Prepares suggestions for recent uploads right away, with the signed-in session
    // (the background job does the same continuously once its API key exists)
    const preparing = new Map();
    app.post('/api/suggestions/prepare', requireSession, jsonBody, (req, res) => {
        if (!suggester) return res.status(503).json({ error: 'unavailable' });
        const userId = req.session.userId;
        if (preparing.get(userId)?.running) return res.json(preparing.get(userId));
        const days = Math.min(90, Math.max(1, Number(req.body?.days) || 28));
        const ids = Array.isArray(req.body?.assetIds) ? req.body.assetIds.filter(id => UUID.test(id)).slice(0, 50) : null;
        const token = req.session.token;
        const state = { running: true, done: 0, total: 0, outcomes: {} };
        preparing.set(userId, state);
        (async () => {
            try {
                let targets = ids;
                if (!targets) {
                    const since = new Date(Date.now() - days * 24 * 3600e3).toISOString();
                    const { items } = await immich.searchMetadata(token, { createdAfter: since, type: 'IMAGE', size: 60, page: 1 });
                    targets = items.filter(a => !a.ownerId || a.ownerId === userId).map(a => a.id);
                }
                state.total = targets.length;
                for (const id of targets) {
                    try {
                        const outcome = await suggester.process(userId, token, id);
                        state.outcomes[outcome] = (state.outcomes[outcome] ?? 0) + 1;
                    } catch (error) {
                        state.outcomes.error = (state.outcomes.error ?? 0) + 1;
                        log.warn(`Suggestions for ${id} failed: ${error.message}`);
                    }
                    state.done++;
                }
                await suggester.prepareSubjects(userId, token).catch(error => log.warn(`Subjects failed: ${error.message}`));
                // Asked for while looking at the app: no push notification for these
                suggester.markNotified(userId, suggester.pendingNotification(userId));
            } finally {
                state.running = false;
            }
        })();
        res.status(202).json(state);
    });

    app.post('/api/background/check', requireSession, (req, res) => {
        background?.enqueue(req.session.userId, 'poll');
        res.json({ ok: true });
    });

    app.get('/api/timeline/buckets', requireSession, asUser(async (req, res) => {
        res.json(await immich.buckets(req.session.token));
    }));

    app.get('/api/timeline/bucket', requireSession, asUser(async (req, res) => {
        const { month } = req.query;
        if (typeof month !== 'string' || !MONTH.test(month)) return res.status(400).json({ error: 'invalid_month' });
        res.json(await immich.bucket(req.session.token, month));
    }));

    // ---- Editor ----

    app.get('/edit/:id', (req, res) => {
        if (!UUID.test(req.params.id)) return page(res, 404, messagePage({ title: 'Not found', message: 'This photo does not exist.', action: { href: '/', label: 'Back to photos' } }));
        if (!req.session) return res.redirect(302, `/auth/login?return=${encodeURIComponent(`/edit/${req.params.id}`)}`);
        page(res, 200, editorPage({ assetId: req.params.id, name: req.session.name }));
    });

    app.get('/api/edit/:id', requireSession, editorRoute(async (req, res) => {
        const id = assetParam(req, res);
        if (id) res.json(await editor.context(req.session.token, id));
    }));

    app.post('/api/edit/:id/save', requireSession, jsonBody, editorRoute(async (req, res) => {
        const id = assetParam(req, res);
        if (!id) return;
        const originalId = await editor.resolveOriginal(req.session.token, id);
        const suggestionId = typeof req.body?.suggestionId === 'string' ? req.body.suggestionId : null;
        const suggestion = suggestionId && suggester ? suggester.get(req.session.userId, suggestionId) : null;
        const userId = req.session.userId;
        const recipe = req.body?.recipe;
        const job = editor.startSave({
            token: req.session.token, userId, originalId, recipe, source: suggestion ? 'suggestion' : 'manual', replace: req.body?.replace === true,
            onDone: suggestion ? () => suggester.accepted(userId, suggestion.id, recipe) : null,
        });
        res.status(202).json({ jobId: job.id });
    }));

    app.get('/api/jobs/:id', requireSession, (req, res) => {
        const job = editor?.job(req.params.id, req.session.userId);
        if (!job) return res.status(404).json({ error: 'not_found' });
        res.json(job);
    });

    app.post('/api/edit/:id/discard', requireSession, jsonBody, editorRoute(async (req, res) => {
        const id = assetParam(req, res);
        if (!id) return;
        const editId = req.body?.all === true ? 'all' : req.body?.editId;
        if (typeof editId !== 'string') return res.status(400).json({ error: 'invalid_edit' });
        const originalId = await editor.resolveOriginal(req.session.token, id);
        res.json(await editor.discard(req.session.token, originalId, editId, req.session.userId));
    }));

    app.post('/api/edit/:id/show', requireSession, jsonBody, editorRoute(async (req, res) => {
        const id = assetParam(req, res);
        if (!id) return;
        const editId = req.body?.editId ?? null;
        if (editId !== null && typeof editId !== 'string') return res.status(400).json({ error: 'invalid_edit' });
        const originalId = await editor.resolveOriginal(req.session.token, id);
        await editor.show(req.session.token, originalId, editId);
        res.json({ ok: true });
    }));

    // RAW source: develops the paired DNG and fits the JPEG look on first use
    // The camera look of a RAW kept as the original, for the editor's preview
    app.get('/api/edit/:id/look.jpg', requireSession, editorRoute(async (req, res) => {
        const id = assetParam(req, res);
        if (!id) return;
        const bytes = await rawService?.preview(req.session.token, id);
        if (!bytes) return res.status(404).json({ error: 'not_found' });
        res.set('Cache-Control', 'private, max-age=86400').type('image/jpeg').send(bytes);
    }));

    app.get('/api/edit/:id/raw', requireSession, editorRoute(async (req, res) => {
        const id = assetParam(req, res);
        if (!id) return;
        if (!rawService) return res.json({ available: false, reason: 'unavailable' });
        const originalId = await editor.resolveOriginal(req.session.token, id);
        const { baseline, ...info } = await rawService.info(req.session.token, originalId);
        res.json({ ...info, baseline: info.available ? baseline : undefined });
    }));

    app.get('/api/edit/:id/raw/preview', requireSession, editorRoute(async (req, res) => {
        const id = assetParam(req, res);
        if (!id) return;
        const originalId = await editor.resolveOriginal(req.session.token, id);
        const bytes = rawService?.previewBinary(originalId);
        if (!bytes) return res.status(404).json({ error: 'not_found' });
        res.set('Cache-Control', 'private, max-age=3600').type('application/octet-stream').send(bytes);
    }));

    // Tools masks: computed on first use (the Tools tab), then cached
    app.get('/api/assets/:id/masks', requireSession, editorRoute(async (req, res) => {
        const id = assetParam(req, res);
        if (!id) return;
        if (!maskStore) return res.status(503).json({ error: 'tools_unavailable' });
        res.json(await maskStore.info(req.session.token, id));
    }));

    app.get('/api/assets/:id/masks/:kind', requireSession, async (req, res) => {
        if (!UUID.test(req.params.id)) return res.status(400).json({ error: 'invalid_asset' });
        if (!(await immich.asset(req.session.token, req.params.id).then(() => true, () => false))) return res.status(404).json({ error: 'not_found' });
        const bytes = maskStore?.png(req.params.id, req.params.kind.replace(/\.png$/, ''));
        if (!bytes) return res.status(404).json({ error: 'not_found' });
        res.set('Cache-Control', 'private, max-age=86400').type('image/png').send(bytes);
    });

    app.get('/media/:id/:size', requireSession, asUser(async (req, res) => {
        const { id, size } = req.params;
        if (!UUID.test(id) || !MEDIA_SIZES.has(size)) return res.status(400).json({ error: 'invalid_media' });

        const upstream = await immich.media(req.session.token, id, size, {
            ifNoneMatch: req.get('if-none-match'),
            ifModifiedSince: req.get('if-modified-since'),
        });
        const passHeaders = () => {
            res.set('Cache-Control', 'private, max-age=86400');
            for (const name of ['etag', 'last-modified']) {
                const value = upstream.headers.get(name);
                if (value) res.set(name, value);
            }
        };
        if (upstream.status === 304) {
            passHeaders();
            return res.status(304).end();
        }
        const type = upstream.headers.get('content-type') || '';
        if (!upstream.ok || !type.startsWith('image/') || !upstream.body) {
            await upstream.body?.cancel();
            const status = upstream.status === 404 ? 404 : 502;
            return res.status(status).json({ error: status === 404 ? 'not_found' : 'upstream_error' });
        }
        passHeaders();
        res.type(type);
        const length = upstream.headers.get('content-length');
        if (length) res.set('Content-Length', length);
        try {
            await pipeline(Readable.fromWeb(upstream.body), res);
        } catch (error) {
            // The browser cancelled the image (scrolled past it); nothing left to answer
            if (!res.headersSent) throw error;
        }
    }));

    app.use((req, res) => {
        if (req.path.startsWith('/api/') || req.path.startsWith('/media/')) return res.status(404).json({ error: 'not_found' });
        page(res, 404, messagePage({ title: 'Not found', message: 'This page does not exist.', action: { href: '/', label: 'Back to photos' } }));
    });

    app.use((error, req, res, next) => {
        log.error(`${req.method} ${req.path} failed: ${error.message}`);
        if (res.headersSent) return next(error);
        if (req.path.startsWith('/api/') || req.path.startsWith('/media/')) return res.status(502).json({ error: 'upstream_error' });
        page(res, 502, messagePage({
            title: 'Photos are unavailable',
            message: 'Immich could not be reached. Try again in a moment.',
            action: { href: req.path.startsWith('/auth/') ? '/auth/login' : '/', label: 'Try again' },
        }));
    });

    return app;
}
