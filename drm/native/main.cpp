/**
 * main.cpp — C++ glue: lease/playback callbacks and recovery subsystem.
 *
 * Recovery state machine
 * ─────────────────────
 *
 *   ┌──────────────────────────────────────────────────────┐
 *   │                       Running                        │◄──────────────┐
 *   └──────────────────────────────┬───────────────────────┘               │
 *                                  │ Lease end / Playback error             │
 *                                  ▼                                        │
 *   ┌──────────────────────────────────────────────────────┐               │
 *   │                      Scheduled                       │               │
 *   │   (event queued; worker waking; backoff pending)     │               │
 *   └──────────────────────────────┬───────────────────────┘               │
 *                                  │ backoff elapsed                        │
 *                                  ▼                                        │
 *   ┌──────────────────────────────────────────────────────┐               │
 *   │                     Refreshing                       │               │
 *   │   (refresh_decrypt_ctx() in progress; requests       │               │
 *   │    gated at hybris_open_kd_ctx_from_uri())              │               │
 *   └───────────────┬──────────────────────────────┬───────┘               │
 *                   │ preshareCtx non-null          │ preshareCtx NULL      │
 *                   ▼                               ▼                       │
 *   ┌───────────────────────────┐   ┌───────────────────────────┐          │
 *   │         Running           │   │          Failed            │          │
 *   │ consec_fails = 0          │   │ consec_fails++             │          │
 *   │ normal service resumes    │   │ auto-schedules retry       │──────────┘
 *   └───────────────────────────┘   └───────────────────────────┘
 *
 * Auto-retry on failure
 * ─────────────────────
 * When refresh_decrypt_ctx() succeeds but preshareCtx remains NULL (e.g.
 * transient Apple server error, network interruption), no further Apple event
 * arrives, so the worker would stall waiting on the condition variable.
 * To avoid this, the worker self-schedules a retry via schedule_recovery()
 * before looping back.  The retry goes through the same queue and backoff
 * path, ensuring exponential spacing even for self-triggered retries.
 *
 * Coalescing
 * ──────────
 * The queue is drained completely on each wake.  A burst of events
 * (3084 → 3084 → PLAYBACK_ERR) results in one refresh cycle, not three.
 *
 * RecoveryState visibility
 * ────────────────────────
 * get_recovery_state() is exported as extern "C" and returns RecoveryState
 * as a plain int so main.c (and a future HTTP status endpoint or Electron IPC
 * handler) can expose the daemon's current condition without C++ knowledge.
 * Values map directly to the RecoveryState enum below.
 */

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdio>
#include <cstring>
#include <exception>
#include <functional>
#include <mutex>
#include <queue>
#include <thread>
#include <unistd.h>   /* sleep() */
#include <vector>

extern "C" void aml_refresh_decrypt_ctx_guarded(void);
extern "C" int  is_preshare_ctx_ready(void);
extern "C" void hybris_commit_thread_stack(void);

// ---------------------------------------------------------------------------
// RecoveryState — the daemon's lifecycle state machine
// ---------------------------------------------------------------------------

enum class RecoveryState : int {
    Running    = 0,  // Normal operation; all requests served
    Scheduled  = 1,  // Recovery event queued; worker waking; backoff pending
    Refreshing = 2,  // refresh_decrypt_ctx() in flight; requests gated
    Failed     = 3,  // Last cycle failed; auto-retry queued
};

static std::atomic<RecoveryState> g_recovery_state{RecoveryState::Running};
/* Finished refresh cycles, successful or not; lets a caller wait for the cycle it asked for. */
static std::atomic<unsigned> g_refresh_cycles{0};
/* Refresh cycles that failed in a row; 0 while the session works. */
static std::atomic<int> g_refresh_failures{0};

// Predicate that gates key-context requests while a recovery cycle runs.
// Returns 1 when the daemon is not in its normal Running state.
extern "C" int is_recovery_active(void)
{
    return (g_recovery_state.load() != RecoveryState::Running) ? 1 : 0;
}

// A refresh cannot repair every broken session: some keep failing until the process restarts. The engine watches this
// count to hold its work meanwhile and to restart when it keeps growing.
extern "C" int hybris_recovery_failures(void)
{
    return g_refresh_failures.load();
}

// ---------------------------------------------------------------------------
// Recovery queue
// ---------------------------------------------------------------------------

// Event codes pushed into the recovery queue.
static const int kPlaybackErrSentinel = -1;  // playback error from pbErrCb
static const int kRetryInternal       = -2;  // self-scheduled retry on failure

// Exponential backoff: 1 → 2 → 5 → 10 → 30 seconds.
// kBackoffMaxIdx is reused indefinitely so retries never stop.
static const int kBackoffSecs[]   = {1, 2, 5, 10, 30};
static const int kBackoffMaxIdx   = 4;

static std::mutex               g_recovery_mtx;
static std::condition_variable  g_recovery_cv;
static std::queue<int>          g_recovery_q;

// Whether a session is up. drm_shutdown clears it (through g_drm_shutdown_hook), drm-level init sets it: with no session
// there is nothing to refresh, and a worker that kept re-requesting leases after a sign-out would hold g_fp_call_mutex
// across network calls and stall the next key open.
static std::atomic<bool> g_recovery_active{false};

extern "C" void recovery_set_active(int on)
{
    g_recovery_active.store(on != 0);
    if (!on) {
        {
            std::lock_guard<std::mutex> lk(g_recovery_mtx);
            while (!g_recovery_q.empty()) g_recovery_q.pop();
        }
        g_recovery_cv.notify_all();
    }
}

static void schedule_recovery(int code)
{
    if (!g_recovery_active.load()) return;
    {
        std::lock_guard<std::mutex> lk(g_recovery_mtx);
        g_recovery_q.push(code);
    }
    g_recovery_cv.notify_one();
}

// ---------------------------------------------------------------------------
// Recovery worker — the single owner of retry timing and reacquisition
// ---------------------------------------------------------------------------

static void recovery_worker()
{
    hybris_commit_thread_stack(); // refresh_decrypt_ctx() runs Apple's lease and key code on this thread
    int consec_fails = 0;

    while (true) {

        // ── Wait for at least one event ─────────────────────────────────────
        std::vector<int> burst;
        {
            std::unique_lock<std::mutex> lk(g_recovery_mtx);
            g_recovery_cv.wait(lk, []{
                return !g_recovery_q.empty();
            });
            // Drain the entire queue (coalescing).
            while (!g_recovery_q.empty()) {
                burst.push_back(g_recovery_q.front());
                g_recovery_q.pop();
            }
        }

        if (!g_recovery_active.load()) {  // signed out while waiting: nothing to recover
            g_recovery_state.store(RecoveryState::Running);
            consec_fails = 0;
            g_refresh_failures.store(0);
            continue;
        }
        g_recovery_state.store(RecoveryState::Scheduled);

        // ── Log every code in the burst ─────────────────────────────────────
        fprintf(stderr, "[recovery] STATE=Scheduled — %zu event(s) coalesced:\n",
                burst.size());
        for (int c : burst) {
            switch (c) {
                case kPlaybackErrSentinel:
                    fprintf(stderr, "[recovery]   PLAYBACK_ERROR\n");
                    break;
                case kRetryInternal:
                    fprintf(stderr, "[recovery]   RETRY_INTERNAL "
                                    "(self-scheduled after failed refresh)\n");
                    break;
                case 3084:
                    fprintf(stderr, "[recovery]   LEASE_END code=3084 "
                                    "(server revoke — simultaneous playback "
                                    "or natural expiry)\n");
                    break;
                default:
                    fprintf(stderr, "[recovery]   LEASE_END code=%d "
                                    "(unknown — logging for future mapping)\n", c);
                    break;
            }
        }

        // ── Exponential backoff ─────────────────────────────────────────────
        int idx   = (consec_fails <= kBackoffMaxIdx) ? consec_fails
                                                      : kBackoffMaxIdx;
        int delay = kBackoffSecs[idx];

        if (consec_fails == 0) {
            fprintf(stderr,
                "[recovery] RECOVERY_SCHEDULED attempt=1 backoff=%ds\n",
                delay);
        } else {
            fprintf(stderr,
                "[recovery] RECOVERY_SCHEDULED attempt=%d backoff=%ds "
                "(Apple may still be rejecting — retrying indefinitely)\n",
                consec_fails + 1, delay);
        }
        sleep(delay);
        if (!g_recovery_active.load()) {  // the session ended during the backoff
            g_recovery_state.store(RecoveryState::Running);
            consec_fails = 0;
            g_refresh_failures.store(0);
            continue;
        }

        // ── Enter Refreshing state — gate incoming client requests ──────────
        {   // Whatever failed before now is covered by this refresh; a second one would only disturb the new keys.
            std::lock_guard<std::mutex> lk(g_recovery_mtx);
            while (!g_recovery_q.empty()) g_recovery_q.pop();
        }
        g_recovery_state.store(RecoveryState::Refreshing);
        fprintf(stderr, "[recovery] STATE=Refreshing — calling refresh_decrypt_ctx()\n");

        // Single-threaded by design: the worker is the only caller of
        // refresh_decrypt_ctx().  No other code path calls it directly.
        aml_refresh_decrypt_ctx_guarded();

        // ── Evaluate success ────────────────────────────────────────────────
        // is_preshare_ctx_ready() reads preshareCtx under g_ctx_mutex (main.c).
        // A non-null context means Apple accepted the new lease and FairPlay
        // key derivation succeeded — requests can resume.
        if (!g_recovery_active.load()) {  // signed out during the refresh: a retry would never come
            consec_fails = 0;
            g_refresh_failures.store(0);
            g_recovery_state.store(RecoveryState::Running);
        } else if (is_preshare_ctx_ready()) {
            consec_fails = 0;
            g_refresh_failures.store(0);
            g_recovery_state.store(RecoveryState::Running);
            fprintf(stderr,
                "[recovery] STATE=Running — REFRESH_SUCCESS, "
                "decrypt context ready, HTTP servers resuming normal operation\n");
        } else {
            consec_fails++;
            g_refresh_failures.store(consec_fails);
            g_recovery_state.store(RecoveryState::Failed);

            int next_idx   = (consec_fails <= kBackoffMaxIdx) ? consec_fails
                                                               : kBackoffMaxIdx;
            int next_delay = kBackoffSecs[next_idx];
            fprintf(stderr,
                "[recovery] STATE=Failed — REFRESH_FAILED "
                "ctx_ready=false consecutive_fails=%d retrying_in=%ds\n",
                consec_fails, next_delay);

            // Self-schedule a retry so the daemon keeps trying even when
            // Apple sends no further lease-end event (e.g. transient network
            // failure during the refresh).  The retry goes through the normal
            // queue + backoff path, so exponential spacing is preserved.
            schedule_recovery(kRetryInternal);
        }
        g_refresh_cycles.fetch_add(1);  // last, so that a waiting key open sees how the cycle ended
    }
}

template <typename Done>
static bool wait_for(int timeout_ms, Done done)
{
    for (int waited = 0; !done(); waited += 100) {
        if (waited >= timeout_ms) return false;
        std::this_thread::sleep_for(std::chrono::milliseconds(100));
    }
    return true;
}

// Blocks while a refresh is pending or running. 1 once the daemon is back to Running.
extern "C" int recovery_wait_idle(int timeout_ms)
{
    return wait_for(timeout_ms, [] { return g_recovery_state.load() == RecoveryState::Running; }) ? 1 : 0;
}

// A key open failed inside Apple's code. When a lease goes bad Apple often sends no lease-end event, and every
// later key open fails with "Invalid CKC" until the process restarts, so the failure itself triggers a refresh.
// Blocks until a refresh cycle has finished; 1 if the decrypt context came back.
extern "C" int recovery_refresh_and_wait(int timeout_ms)
{
    if (!g_recovery_active.load()) return 0;
    unsigned before = g_refresh_cycles.load();
    schedule_recovery(kPlaybackErrSentinel);
    if (!wait_for(timeout_ms, [before] { return g_refresh_cycles.load() != before; })) return 0;
    // Not the state: another event may have scheduled the next cycle already.
    return hybris_recovery_failures() == 0 && is_preshare_ctx_ready();
}

// Called once leaseMgr and FHinstance are ready (drm_lib_init).
// Idempotent: one worker for the life of the process. A second init (sign-in after a failed session reuse, a stop and a
// start) used to add another worker, and the two then fought over the recovery state.
extern "C" void start_recovery_thread(void)
{
    static std::once_flag once;
    std::call_once(once, [] { std::thread(recovery_worker).detach(); });
    g_recovery_active.store(true);
}

// ---------------------------------------------------------------------------
// SVPlaybackLeaseManager callbacks
//
// CONTRACT: return as fast as possible.  Do NOT call any library function,
// perform I/O, or acquire any lock that the lease manager might also hold.
// ---------------------------------------------------------------------------

static void endLeaseCb(int const &c)
{
    fprintf(stderr, "[.] LEASE_END code=%d — scheduling async recovery\n", c);
    schedule_recovery(c);
    // Returns immediately.  recovery_worker handles reacquisition.
}

static void pbErrCb(void *)
{
    fprintf(stderr, "[.] PLAYBACK_ERROR — scheduling async recovery\n");
    schedule_recovery(kPlaybackErrSentinel);
    // Returns immediately.  recovery_worker handles context refresh.
}

// endLeaseCallback and pbErrCallback are Bionic-compatible std::function objects
// defined in hybris_stubs.c as 32-byte zero-initialized buffers (empty functions).
// Proper Bionic vtable-wrapped callbacks are set up by hybris_init_callbacks().
extern "C" void endLeaseCbExport(const int *code_ptr) { endLeaseCb(*code_ptr); }
extern "C" void pbErrCbExport(void *arg) { pbErrCb(arg); }

