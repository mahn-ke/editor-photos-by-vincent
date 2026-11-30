// Push notifications through Gotify (notifications.by.vincent.mahn.ke). Off unless an
// application token is configured (GOTIFY_TOKEN); every user's notifications go to that one
// Gotify application.

export function createNotifier({ url, token, fetch = globalThis.fetch, log = console }) {
    const enabled = Boolean(url && token);
    return {
        enabled,
        // `click`: opened when the notification is tapped (Gotify's Android app)
        async send({ title, message, click, priority = 5 }) {
            if (!enabled) return false;
            const response = await fetch(`${url}/message`, {
                method: 'POST',
                headers: { 'content-type': 'application/json', 'x-gotify-key': token },
                body: JSON.stringify({
                    title, message, priority,
                    extras: click ? { 'client::notification': { click: { url: click } } } : undefined,
                }),
                signal: AbortSignal.timeout(15000),
            });
            await response.body?.cancel();
            if (!response.ok) throw new Error(`Gotify answered ${response.status}`);
            log.info?.(`Notification sent: ${message}`);
            return true;
        },
    };
}

export const suggestionsMessage = n => `${n} new photo suggestion${n === 1 ? '' : 's'} - Tap to open and review!`;

// Background jobs that mean a batch of uploads is still being worked through
const BATCH_KINDS = ['new-asset', 'suggest', 'suggest-backfill'];

// The first notification of a batch waits this long after the first new suggestion was
// processed, so a day of uploads ends up in one notification
export const NOTIFY_DELAY_MS = 24 * 3600e3;

// Called after the subjects of new suggestions are prepared (and after every poll), with the
// user's pending background jobs by kind. Processing goes on as usual, but the notification goes
// out only once `delayMs` passed since the oldest new suggestion (or cleanup photo) was processed
// and no batch is being worked through; it then counts every new card since the last one.
// `beforeSend` runs right before sending (to drop suggestions of photos deleted meanwhile).
// Without a token nothing is sent, but the suggestions still count as announced, so turning
// notifications on later doesn't announce old ones. A failed send is retried after the next poll.
export function createAnnouncer({ suggester, notifier, baseUrl, delayMs = NOTIFY_DELAY_MS, now = Date.now, log = console }) {
    return async function announce(userId, pending = {}, { beforeSend } = {}) {
        if (BATCH_KINDS.some(kind => pending[kind])) return 'busy';
        let news = suggester.pendingNotification(userId);
        if (!news.count || !notifier.enabled) {
            suggester.markNotified(userId, news);
            return news.count ? 'disabled' : 'nothing';
        }
        if (now() - news.since < delayMs) return 'waiting';
        if (beforeSend) {
            await beforeSend();
            news = suggester.pendingNotification(userId);
            if (!news.count) return 'nothing';
        }
        try {
            await notifier.send({ title: 'editor.photos', message: suggestionsMessage(news.count), click: `${baseUrl}/` });
        } catch (error) {
            log.warn(`Notification for ${userId} failed: ${error.message}`);
            return 'failed';
        }
        suggester.markNotified(userId, news);
        return 'sent';
    };
}
