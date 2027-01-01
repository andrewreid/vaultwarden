// The scheduled jobs of the server, and how to run them from the outside. See docs/ha/JOB-01-schedule-inventory.md.

// What each job logs when it runs. The log is the only thing that all jobs have in common and that shows from the
// outside, so these have to follow when a message changes.
export const JOBS = {
    SEND_PURGE_SCHEDULE: "Purging sends",
    TRASH_PURGE_SCHEDULE: "Purging trashed ciphers",
    INCOMPLETE_2FA_SCHEDULE: "Sending notifications for incomplete 2FA logins",
    EMERGENCY_NOTIFICATION_REMINDER_SCHEDULE: "Start emergency_notification_reminder_job",
    EMERGENCY_REQUEST_TIMEOUT_SCHEDULE: "Start emergency_request_timeout_job",
    EVENT_CLEANUP_SCHEDULE: "Start events cleanup job",
    AUTH_REQUEST_PURGE_SCHEDULE: "Purging auth requests",
    DUO_CONTEXT_PURGE_SCHEDULE: "Purging Duo authentication contexts",
    PURGE_INCOMPLETE_SSO_AUTH: "Purging expired sso_auth",
    PURGE_SENDS_OTP: "Purging expired sends_otp",
};
// The message has to be all that follows the level
export const runs = (server, job) => server.log.split(`[DEBUG] ${JOBS[job]}\n`).length - 1;
export const jobsThatRan = (server) => Object.keys(JOBS).filter((job) => runs(server, job)).sort();

// Runs the given jobs each second, so that none has to be waited for, and no others
export const EAGER_PERIOD_MS = 1_000;
export const EAGER_POLL_MS = 50;
export const eager = (jobs) => ({
    JOB_POLL_INTERVAL_MS: String(EAGER_POLL_MS),
    ...Object.fromEntries(Object.keys(JOBS).map((job) => [job, jobs.includes(job) ? "* * * * * *" : ""])),
});
export const eagerJobs = eager(Object.keys(JOBS));
export const WITH_EVENTS = { ORG_EVENTS_ENABLED: "true", EVENTS_DAYS_RETAIN: "1" };
