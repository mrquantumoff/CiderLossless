/* The curl write-callback watcher table in drm_hybris.c: no two live handles share a slot, the table grows past its
 * first chunk, and the write shim only accepts addresses that are real slots. The whole file is included to reach its
 * static functions; the Android/hybris entry points are never called, so they stay unresolved. */
#include "../drm_hybris.c"

#include <assert.h>

static void *g_last_ud;
static int fake_fwd(void *handle, int option, ...)
{
    va_list ap;
    va_start(ap, option);
    void *p = va_arg(ap, void *);
    va_end(ap);
    (void)handle;
    if (option == CURLOPT_WRITEDATA_VAL) g_last_ud = p;
    return 0;
}

static size_t sink(char *p, size_t s, size_t n, void *ud)
{
    (void)p;
    (*(int *)ud)++;
    return s * n;
}

int main(void)
{
    enum { N = 1000 }; /* four chunks' worth of live handles */
    static int hits[N];
    static watcher_t *slot[N];
    static char handles[N];

    for (int i = 0; i < N; i++) {
        assert(curl_setopt_intercept(&handles[i], CURLOPT_WRITEDATA_VAL, &hits[i], fake_fwd) == 0);
        assert(curl_setopt_intercept(&handles[i], CURLOPT_WRITEFUNCTION_VAL, (void *)sink, fake_fwd) == 0);
        slot[i] = (watcher_t *)g_last_ud;
        assert(slot[i] != NULL);
    }
    for (int i = 0; i < N; i++)
        for (int j = i + 1; j < N; j++) assert(slot[i] != slot[j]);

    char text[] = "x";
    for (int i = 0; i < N; i++) {
        assert(curl_write_shim(text, 1, 1, slot[i]) == 1);
        assert(hits[i] == 1); /* each handle reaches its own callback and data */
    }
    assert(g_wp_nchunks == 4);

    int stray;
    assert(curl_write_shim(text, 1, 1, &stray) == 0);                   /* not one of ours */
    assert(curl_write_shim(text, 1, 1, (char *)slot[0] + 1) == 0);      /* misaligned */

    /* cleanup frees the slot for the next handle */
    watcher_forget(&handles[0]);
    char fresh;
    assert(curl_setopt_intercept(&fresh, CURLOPT_WRITEFUNCTION_VAL, (void *)sink, fake_fwd) == 0);
    assert(wp_find(&fresh, 0) == slot[0]);

    /* a full table refuses a new handle instead of taking over a live one; that handle runs unpatched */
    static char many[WP_CHUNK * WP_MAX_CHUNKS];
    int shimmed = 0, plain = 0;
    for (size_t i = 0; i < sizeof(many); i++) {
        g_last_ud = NULL;
        curl_setopt_intercept(&many[i], CURLOPT_WRITEFUNCTION_VAL, (void *)sink, fake_fwd);
        if (wp_find(&many[i], 0)) shimmed++; else plain++;
    }
    assert(plain > 0 && g_wp_nchunks == WP_MAX_CHUNKS);
    assert(wp_find(&handles[5], 0) == slot[5]); /* the live ones were left alone */
    (void)shimmed;

    puts("watcher table tests passed");
    return 0;
}
