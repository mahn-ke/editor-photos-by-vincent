// server.test.js (+ the HTTP-observable parts of sessions.test.js)
import { assert, decryptSessionToken, lastRequest, sha256hex, waitFor, withBearer } from '../lib.mjs';

const userRequests = fake => fake.requests.filter(withBearer);

export default {
    name: 'server',
    scenarios: [
        // ---- sign-in ----
        {
            name: 'the start page sends signed-out visitors to sign in', maps: 'server.test.js sign-in (exact)',
            async run({ browser }) {
                const res = await browser().request('/');
                assert.equal(res.status, 302);
                assert.equal(res.headers.get('location'), '/auth/login');
            },
        },
        {
            name: 'runs Immich OAuth with PKCE and returns to the requested page', maps: 'server.test.js sign-in (exact)',
            async run({ browser, fake, server }) {
                const b = browser();
                const { login, callback } = await b.signIn('/?from=test');
                assert.equal(login.status, 302);
                const authorize = lastRequest(fake, '/api/oauth/authorize');
                assert.equal(authorize.body.redirectUri, `${server.publicBase}/auth/callback`);
                assert.match(authorize.body.state, /^[A-Za-z0-9_-]{32}$/);
                assert.match(authorize.body.codeChallenge, /^[A-Za-z0-9_-]{43}$/);
                assert.equal(callback.status, 303);
                assert.equal(callback.headers.get('location'), '/?from=test');
                const exchange = lastRequest(fake, '/api/oauth/callback');
                assert.ok(exchange.body.url.startsWith(`${server.publicBase}/auth/callback?state=`), 'sends the absolute callback URL');
                assert.equal(exchange.body.state, authorize.body.state);
                assert.ok(exchange.body.codeVerifier);
                assert.ok(b.cookies.has('ep_session'));
                assert.ok(!b.cookies.has('ep_login'), 'the login cookie is single-use');
                const home = await b.request('/');
                assert.equal(home.status, 200);
                const page = await home.text();
                assert.match(page, /Test User/);
                assert.doesNotMatch(page, /type="search"|placeholder="Search/i);
                assert.equal(home.headers.get('cache-control'), 'private, no-store');
            },
        },
        {
            name: 'forwards the browser user agent so Immich can label the session', maps: 'server.test.js sign-in (exact)',
            async run({ browser, fake }) {
                const b = browser();
                const login = await b.request('/auth/login');
                await b.request(login.headers.get('location'), { headers: { 'user-agent': 'TestBrowser/1.0' } });
                assert.equal(lastRequest(fake, '/api/oauth/callback').headers['user-agent'], 'TestBrowser/1.0');
            },
        },
        {
            name: 'rejects a callback whose state does not match the login cookie', maps: 'server.test.js sign-in (exact)',
            async run({ browser, fake }) {
                const b = browser();
                const login = await b.request('/auth/login');
                b.cookies.set('ep_login', 'someone-elses-state');
                const callback = await b.request(login.headers.get('location'));
                assert.equal(callback.status, 400);
                assert.ok(!b.cookies.has('ep_session'));
                assert.equal(lastRequest(fake, '/api/oauth/callback'), undefined);
            },
        },
        {
            name: 'rejects an unknown or reused state', maps: 'server.test.js sign-in (exact)',
            async run({ browser }) {
                const b = browser();
                const login = await b.request('/auth/login');
                const target = login.headers.get('location');
                const cookie = b.cookies.get('ep_login');
                assert.equal((await b.request(target)).status, 303);
                const replay = browser();
                replay.cookies.set('ep_login', cookie);
                assert.equal((await replay.request(target)).status, 400);
            },
        },
        {
            name: 'shows an error page when the identity provider refuses', maps: 'server.test.js sign-in (exact)',
            async run({ browser }) {
                const b = browser();
                await b.request('/auth/login');
                const res = await b.request('/auth/callback?error=access_denied&state=x');
                assert.equal(res.status, 400);
                assert.match(await res.text(), /Sign-in failed/);
            },
        },
        {
            name: 'neutralizes open redirects in the return path', maps: 'server.test.js sign-in (exact)',
            async run({ browser }) {
                for (const returnTo of ['//evil.example/', 'https://evil.example/', '/\\evil.example']) {
                    const { callback } = await browser().signIn(returnTo);
                    assert.equal(callback.headers.get('location'), '/', returnTo);
                }
            },
        },
        // ---- signed-in API ----
        {
            name: 'lists month buckets with the user token', maps: 'server.test.js signed-in API (exact)',
            async run({ signedIn, fake }) {
                const b = await signedIn();
                const res = await b.json('/api/timeline/buckets');
                assert.equal(res.status, 200);
                assert.deepEqual(res.body, fake.library.map(m => ({ month: m.month, count: m.assets.length })));
                const upstream = lastRequest(fake, '/api/timeline/buckets');
                assert.match(upstream.headers.authorization, /^Bearer /);
                assert.deepEqual(upstream.query, { visibility: 'timeline', withStacked: 'true' });
            },
        },
        {
            name: 'returns a trimmed month without location or owner data', maps: 'server.test.js signed-in API (exact)',
            async run({ signedIn, fake }) {
                const b = await signedIn();
                const month = fake.library[1];
                const res = await b.json(`/api/timeline/bucket?month=${month.month}`);
                assert.equal(res.status, 200);
                assert.deepEqual(Object.keys(res.body).sort(), ['duration', 'fileCreatedAt', 'id', 'isImage', 'localOffsetHours', 'ratio', 'stackCount']);
                assert.deepEqual(res.body.id, month.assets.map(a => a.id));
                assert.deepEqual(res.body.ratio, month.assets.map(a => a.ratio));
                assert.deepEqual(res.body.isImage, month.assets.map(a => a.isImage));
                assert.deepEqual(res.body.fileCreatedAt, month.assets.map(a => a.fileCreatedAt));
                assert.deepEqual(res.body.duration, month.assets.map(a => a.duration));
                assert.deepEqual(res.body.stackCount, month.assets.map(a => (a.stack ? Number(a.stack[1]) : 0)));
                assert.equal(lastRequest(fake, '/api/timeline/bucket').query.timeBucket, `${month.month}-01T00:00:00.000Z`);
            },
        },
        {
            name: 'validates the month parameter', maps: 'server.test.js signed-in API (exact)',
            async run({ signedIn }) {
                const b = await signedIn();
                for (const month of ['2026-13', '2026-1', 'x', '']) assert.equal((await b.request(`/api/timeline/bucket?month=${month}`)).status, 400, month);
            },
        },
        {
            name: 'streams thumbnails and previews with private caching and revalidation', maps: 'server.test.js signed-in API (exact)',
            async run({ signedIn, fake }) {
                const b = await signedIn();
                const id = fake.library[0].assets[0].id;
                const thumbnail = await b.request(`/media/${id}/thumbnail`);
                assert.equal(thumbnail.status, 200);
                assert.equal(thumbnail.headers.get('content-type'), 'image/svg+xml');
                assert.equal(thumbnail.headers.get('cache-control'), 'private, max-age=86400');
                assert.match(await thumbnail.text(), /^<svg/);
                assert.deepEqual(lastRequest(fake, `/api/assets/${id}/thumbnail`).query, { size: 'thumbnail', edited: 'true' });
                const etag = thumbnail.headers.get('etag');
                assert.ok(etag, 'etag passed on');
                const revalidated = await b.request(`/media/${id}/thumbnail`, { headers: { 'if-none-match': etag } });
                assert.equal(revalidated.status, 304);
                const preview = await b.request(`/media/${id}/preview`);
                assert.equal(preview.status, 200);
                assert.equal(preview.headers.get('content-type'), 'image/png');
                assert.ok((await preview.arrayBuffer()).byteLength > 100);
                assert.equal(lastRequest(fake, `/api/assets/${id}/thumbnail`).query.size, 'preview');
            },
        },
        {
            name: 'refuses malformed media requests without calling Immich', maps: 'server.test.js signed-in API (exact; only user-token requests counted)',
            async run({ signedIn, fake }) {
                const b = await signedIn();
                fake.requests.length = 0;
                assert.equal((await b.request('/media/not-a-uuid/thumbnail')).status, 400);
                assert.equal((await b.request(`/media/${fake.library[0].assets[0].id}/original`)).status, 400);
                assert.equal((await b.request('/media/..%2F..%2Fapi%2Fusers%2Fme/thumbnail')).status, 400);
                assert.ok(!userRequests(fake).some(r => r.path.includes('/api/assets/')));
            },
        },
        {
            name: 'passes 404 through for unknown assets', maps: 'server.test.js signed-in API (exact)',
            async run({ signedIn }) {
                const b = await signedIn();
                assert.equal((await b.request('/media/00000000-0000-4000-8000-000000000000/thumbnail')).status, 404);
            },
        },
        {
            name: 'ends the session when Immich no longer accepts the token', maps: 'server.test.js signed-in API (exact)',
            async run({ signedIn, fake, db }) {
                const b = await signedIn();
                const count = () => db.prepare('SELECT COUNT(*) AS n FROM sessions').get().n;
                const before = count();
                fake.revokeAll();
                const res = await b.request('/api/timeline/buckets');
                assert.equal(res.status, 401);
                assert.ok(!b.cookies.has('ep_session'));
                assert.equal(count(), before - 1);
                assert.equal((await b.request('/')).status, 302);
            },
        },
        // ---- without a session ----
        {
            name: 'API and media answer 401 without a session', maps: 'server.test.js without a session (exact; user-token requests counted)',
            async run({ browser, fake }) {
                const b = browser();
                assert.equal((await b.request('/api/timeline/buckets')).status, 401);
                assert.equal((await b.request(`/media/${fake.library[0].assets[0].id}/thumbnail`)).status, 401);
                assert.equal((await b.json('/api/timeline/buckets')).body.error, 'signed_out');
                assert.equal(userRequests(fake).length, 0);
                assert.ok(!fake.requests.some(r => r.path.startsWith('/api/timeline') || r.path.endsWith('/thumbnail')));
            },
        },
        {
            name: 'health check and static files work', maps: 'server.test.js without a session (exact)',
            async run({ browser }) {
                const b = browser();
                const health = await b.request('/healthz');
                assert.equal(health.status, 200);
                assert.equal(await health.text(), 'ok');
                for (const file of ['/static/app.js', '/static/layout.js', '/static/app.css', '/static/edit/editor.js', '/static/edit/pipeline.js', '/static/icon.svg']) {
                    const res = await b.request(file);
                    assert.equal(res.status, 200, file);
                }
                assert.match((await b.request('/static/app.js')).headers.get('content-type'), /javascript/);
                assert.match((await b.request('/static/app.css')).headers.get('content-type'), /text\/css/);
                assert.equal((await b.request('/static/nope.js')).status, 404);
            },
        },
        {
            name: 'sends security headers', maps: 'server.test.js without a session (exact)',
            async run({ browser }) {
                const res = await browser().request('/signed-out');
                assert.equal(res.status, 200);
                assert.match(res.headers.get('content-security-policy'), /script-src 'self'/);
                assert.match(res.headers.get('content-security-policy'), /frame-ancestors 'none'/);
                assert.equal(res.headers.get('x-content-type-options'), 'nosniff');
                assert.equal(res.headers.get('referrer-policy'), 'same-origin');
                assert.equal(res.headers.get('x-powered-by'), null);
            },
        },
        {
            name: 'unknown pages are a 404 page, unknown API paths a JSON 404', maps: 'server.js fallbacks (new, exact)',
            async run({ browser }) {
                const b = browser();
                const page = await b.request('/nope');
                assert.equal(page.status, 404);
                assert.match(await page.text(), /This page does not exist/);
                const api = await b.json('/api/nope');
                assert.equal(api.status, 404);
                assert.deepEqual(api.body, { error: 'not_found' });
            },
        },
        // ---- sign-out ----
        {
            name: 'sign-out requires a same-origin request', maps: 'server.test.js sign-out (exact)',
            async run({ signedIn }) {
                const b = await signedIn();
                const res = await b.request('/auth/logout', { method: 'POST', origin: false });
                assert.equal(res.status, 403);
                assert.equal((await b.request('/api/timeline/buckets')).status, 200, 'still signed in');
                assert.equal((await b.request('/auth/logout', { method: 'POST', origin: 'https://evil.example' })).status, 403);
            },
        },
        {
            name: 'sign-out ends the Immich session and the local session', maps: 'server.test.js sign-out (exact)',
            async run({ signedIn, fake }) {
                const b = await signedIn();
                const tokensBefore = fake.tokens.size;
                const res = await b.request('/auth/logout', { method: 'POST' });
                assert.equal(res.status, 303);
                assert.equal(res.headers.get('location'), '/signed-out');
                assert.ok(lastRequest(fake, '/api/auth/logout'));
                assert.equal(fake.tokens.size, tokensBefore - 1);
                assert.ok(!b.cookies.has('ep_session'));
                assert.equal((await b.request('/api/timeline/buckets')).status, 401);
                assert.match(await (await b.request('/signed-out')).text(), /Sign in again/);
            },
        },
        // ---- mobile API ----
        {
            name: 'mobile API needs a valid Immich token and serves the user\'s suggestions', maps: 'server.test.js mobile API (exact)',
            async run({ server, fake }) {
                const base = server.local;
                assert.equal((await fetch(`${base}/api/mobile/info`).then(r => r.json())).service, 'editor-photos');
                assert.equal((await fetch(`${base}/api/mobile/suggestions`)).status, 401);
                assert.equal((await fetch(`${base}/api/mobile/suggestions`, { headers: { authorization: 'Bearer nope' } })).status, 401);
                const token = 'mobile-test-token';
                fake.tokens.add(token);
                const res = await fetch(`${base}/api/mobile/suggestions`, { headers: { authorization: `Bearer ${token}` } });
                assert.equal(res.status, 200);
                assert.equal(res.headers.get('cache-control'), 'private, no-store');
                assert.ok(Array.isArray((await res.json()).suggestions));
                const feedback = await fetch(`${base}/api/mobile/suggestions/unknown/feedback`, { method: 'POST', headers: { authorization: `Bearer ${token}`, 'content-type': 'application/json' }, body: JSON.stringify({ action: 'dismissed' }) });
                assert.equal(feedback.status, 404, 'no Origin header needed, unknown suggestion is 404');
                assert.equal((await fetch(`${base}/api/mobile/assets/not-a-uuid/masks`, { headers: { authorization: `Bearer ${token}` } })).status, 400);
            },
        },
        // ---- sessions.test.js, observed through HTTP and the SQLite file ----
        {
            name: 'session: token stored encrypted with a key from the cookie, keyed by sha256(cookie)', maps: 'sessions.test.js stores the token encrypted (exact, plus byte format)',
            async run({ signedIn, fake, db }) {
                const before = new Set(fake.tokens);
                const b = await signedIn();
                const token = [...fake.tokens].find(t => !before.has(t));
                const cookie = b.cookies.get('ep_session');
                assert.match(cookie, /^[A-Za-z0-9_-]{43}$/);
                const row = db.prepare('SELECT * FROM sessions WHERE id = ?').get(sha256hex(cookie));
                assert.ok(row, 'row id is the sha256 of the cookie');
                assert.ok(!Buffer.from(row.token).includes(Buffer.from(token)), 'token is not stored in plaintext');
                assert.equal(Buffer.from(row.token).length, 12 + 16 + Buffer.byteLength(token), 'iv ‖ tag ‖ ciphertext');
                assert.equal(decryptSessionToken(cookie, row.token), token, 'AES-256-GCM with HKDF-SHA256(cookie, "editor-photos immich token")');
                assert.equal(row.user_id, fake.library ? '6b1c7a52-3f0e-4c2a-9d51-2f6e8a0c4b17' : row.user_id);
                assert.equal(row.name, 'Test User');
                assert.ok(Math.abs(row.created_at - Date.now()) < 60000 && row.last_seen === row.created_at);
            },
        },
        {
            name: 'session: tampered cookies and a token row swapped from another session find no session', maps: 'sessions.test.js unknown, malformed or tampered cookies (exact)',
            async run({ signedIn, browser, db, write }) {
                const a = await signedIn();
                const cookie = a.cookies.get('ep_session');
                const t = browser();
                t.cookies.set('ep_session', `${cookie.slice(0, -1)}${cookie.endsWith('A') ? 'B' : 'A'}`);
                assert.equal((await t.request('/')).status, 302);
                const s = browser();
                s.cookies.set('ep_session', 'short');
                assert.equal((await s.request('/')).status, 302);
                const other = await signedIn();
                const otherCookie = other.cookies.get('ep_session');
                const stolen = db.prepare('SELECT token FROM sessions WHERE id = ?').get(sha256hex(cookie)).token;
                await write('UPDATE sessions SET token = ? WHERE id = ?', stolen, sha256hex(otherCookie));
                assert.equal((await other.request('/')).status, 302, 'cannot be decrypted with that cookie');
                assert.equal(db.prepare('SELECT COUNT(*) AS n FROM sessions WHERE id = ?').get(sha256hex(otherCookie)).n, 0, 'undecryptable row removed');
                assert.equal((await a.request('/')).status, 200);
            },
        },
        {
            name: 'session: ends after 90 idle days; use within the hour does not touch last_seen, later use does', maps: 'sessions.test.js idle expiry (exact semantics, clock via DB)',
            async run({ signedIn, db, write }) {
                const idle = await signedIn();
                const active = await signedIn();
                const idOf = b => sha256hex(b.cookies.get('ep_session'));
                const day = 24 * 3600e3;
                await write('UPDATE sessions SET last_seen = ? WHERE id = ?', Date.now() - 90 * day - 60000, idOf(idle));
                await write('UPDATE sessions SET last_seen = ? WHERE id = ?', Date.now() - 89 * day, idOf(active));
                assert.equal((await idle.request('/')).status, 302);
                assert.equal(db.prepare('SELECT COUNT(*) AS n FROM sessions WHERE id = ?').get(idOf(idle)).n, 0);
                assert.equal((await active.request('/')).status, 200, 'recent use keeps the session');
                assert.ok(db.prepare('SELECT last_seen FROM sessions WHERE id = ?').get(idOf(active)).last_seen > Date.now() - 60000, 'use extends it');
                const recent = Date.now() - 30 * 60000;
                await write('UPDATE sessions SET last_seen = ? WHERE id = ?', recent, idOf(active));
                await active.request('/');
                assert.equal(db.prepare('SELECT last_seen FROM sessions WHERE id = ?').get(idOf(active)).last_seen, recent, 'written at most hourly');
            },
        },
        {
            name: 'session: the session cookie is HttpOnly, SameSite=Lax, path / with a 90-day max age; the login cookie lives on /auth', maps: 'server.js cookie options (new, exact)',
            async run({ server }) {
                const login = await fetch(`${server.local}/auth/login`, { redirect: 'manual' });
                const loginCookie = login.headers.getSetCookie().find(c => c.startsWith('ep_login='));
                assert.match(loginCookie, /Max-Age=600/i);
                assert.match(loginCookie, /Path=\/auth/i);
                assert.match(loginCookie, /HttpOnly/i);
                assert.match(loginCookie, /SameSite=Lax/i);
                const state = /^ep_login=([^;]+)/.exec(loginCookie)[1];
                const callback = await fetch(server.local + login.headers.get('location').slice(server.publicBase.length), { redirect: 'manual', headers: { cookie: `ep_login=${state}` } });
                const cookies = callback.headers.getSetCookie();
                const session = cookies.find(c => c.startsWith('ep_session='));
                assert.match(session, /Max-Age=7776000/i);
                assert.match(session, /Path=\/(;|$)/i);
                assert.match(session, /HttpOnly/i);
                assert.match(session, /SameSite=Lax/i);
                assert.doesNotMatch(session, /Secure/i, 'not Secure on http');
                assert.ok(cookies.some(c => /^ep_login=;/.test(c) && /Path=\/auth/i.test(c)), 'login cookie cleared');
            },
        },
        {
            name: 'session: login state is single-use across browsers', maps: 'sessions.test.js login states single-use (exact; 10-minute expiry not observable)',
            async run({ browser }) {
                const b = browser();
                const login = await b.request('/auth/login');
                const target = login.headers.get('location');
                const state = b.cookies.get('ep_login');
                assert.equal((await b.request(target)).status, 303);
                const again = browser();
                again.cookies.set('ep_login', state);
                const res = await again.request(target);
                assert.equal(res.status, 400);
                assert.match(await res.text(), /Sign-in expired/);
                await waitFor(() => true);
            },
        },
    ],
};
