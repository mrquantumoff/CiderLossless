/* The lease-recovery worker in native/main.cpp: failed refreshes are counted for the engine, a success or a sign-out
 * clears the count, and a sign-out during a refresh leaves nothing stuck. Apple's code is replaced by the stubs below. */
#undef NDEBUG
#include "../native/main.cpp"

#include <cassert>

static std::atomic<int> g_ready{0};
static std::atomic<bool> g_hold{false}, g_inside{false};

extern "C" void aml_refresh_decrypt_ctx_guarded(void)
{
    g_inside = true;
    while (g_hold) std::this_thread::sleep_for(std::chrono::milliseconds(5));
    g_inside = false;
}
extern "C" int is_preshare_ctx_ready(void) { return g_ready; }
extern "C" void hybris_commit_thread_stack(void) {}

int main()
{
    start_recovery_thread();
    assert(hybris_recovery_failures() == 0);

    assert(!recovery_refresh_and_wait(5000));
    assert(hybris_recovery_failures() == 1);
    assert(!recovery_wait_idle(0));

    g_ready = 1; /* the retry the worker scheduled for itself succeeds */
    assert(recovery_wait_idle(5000));
    assert(hybris_recovery_failures() == 0);

    assert(recovery_refresh_and_wait(5000));

    g_ready = 0;
    g_hold = true;
    schedule_recovery(3084);
    while (!g_inside) std::this_thread::sleep_for(std::chrono::milliseconds(5));
    recovery_set_active(0);
    g_hold = false;
    assert(recovery_wait_idle(2000));
    assert(hybris_recovery_failures() == 0);

    printf("recovery tests passed\n");
    fflush(stdout);
    _exit(0); /* the worker never ends */
}
