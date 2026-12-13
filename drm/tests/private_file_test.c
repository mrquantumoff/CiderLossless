#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#ifdef _WIN32
#include <direct.h>
#include <windows.h>
#endif
#include "../private_file.h"

/* A fresh private directory for the test: mkdtemp where it exists, GetTempPath + _mkdir on Windows. */
static int make_temp_dir(char *dir, size_t n)
{
#ifdef _WIN32
    char base[MAX_PATH];
    DWORD len = GetTempPathA(sizeof(base), base);
    if (len == 0 || len >= sizeof(base)) return 0;
    snprintf(dir, n, "%sadam-private-file-%lu", base, (unsigned long)GetCurrentProcessId());
    return _mkdir(dir) == 0 || (access(dir, 0) == 0);
#else
    snprintf(dir, n, "/tmp/adam-private-file-XXXXXX");
    return mkdtemp(dir) != NULL;
#endif
}

#ifndef _WIN32
static mode_t mode_of(const char *path)
{
    struct stat st;
    assert(stat(path, &st) == 0);
    return st.st_mode & 0777;
}
#endif

int main(void)
{
    char dir[300];
    assert(make_temp_dir(dir, sizeof(dir)));
    char buf[512];

    /* A new file is created owner-only, whatever the umask. (Windows has no POSIX mode bits: only the file
     * handling is checked there.) */
#ifndef _WIN32
    umask(0);
#endif
    const char *p = adam_join_path(buf, sizeof(buf), dir, "/MUSIC_TOKEN");
    assert(p);
    FILE *fp = adam_open_private(p);
    assert(fp);
    fputs("secret", fp);
    fclose(fp);
#ifndef _WIN32
    assert(mode_of(p) == 0600);
#endif

    /* A file an earlier version left at 0644 is brought down to 0600 and truncated. */
#ifndef _WIN32
    assert(chmod(p, 0644) == 0);
#endif
    fp = adam_open_private(p);
    assert(fp);
    fputs("x", fp);
    fclose(fp);
#ifndef _WIN32
    assert(mode_of(p) == 0600);
#endif
    fp = fopen(p, "r");
    assert(fp);
    char got[16] = {0};
    assert(fgets(got, sizeof(got), fp) && strcmp(got, "x") == 0);
    fclose(fp);

    /* The atomic write replaces the whole file, keeps it owner-only and leaves no temp file behind. */
    assert(adam_write_private_atomic(p, "replacement", 11) == 0);
    fp = fopen(p, "r");
    assert(fp);
    memset(got, 0, sizeof(got));
    assert(fgets(got, sizeof(got), fp) && strcmp(got, "replacement") == 0);
    fclose(fp);
#ifndef _WIN32
    assert(mode_of(p) == 0600);
#endif
    char tmpname[600];
    snprintf(tmpname, sizeof(tmpname), "%s.tmp", p);
    assert(access(tmpname, 0) != 0);
    /* A target in a directory that does not exist fails cleanly and leaves nothing. */
    char nowhere[600];
    snprintf(nowhere, sizeof(nowhere), "%s/missing/dir/file", dir);
    assert(adam_write_private_atomic(nowhere, "x", 1) != 0);

    /* A path that does not fit is refused, not truncated into a different one. */
    char small[16];
    assert(adam_join_path(small, sizeof(small), "/a/long/base/directory", "/MUSIC_TOKEN") == NULL);
    assert(adam_join_path(small, sizeof(small), "/tmp", "/x") != NULL);
    assert(strcmp(small, "/tmp/x") == 0);
    char exact[8];
    assert(adam_join_path(exact, sizeof(exact), "/abc", "/de") != NULL);   /* 7 chars + NUL */
    assert(adam_join_path(exact, sizeof(exact), "/abc", "/def") == NULL);  /* 8 chars needs 9 */
    assert(adam_join_path(buf, sizeof(buf), NULL, "/x") != NULL && strcmp(buf, "/x") == 0);

    /* An unwritable location reports failure instead of crashing. */
    assert(adam_open_private("/nonexistent-dir-adam/file") == NULL);

    unlink(p);
    rmdir(dir);
    puts("private file helper tests passed");
    return 0;
}
