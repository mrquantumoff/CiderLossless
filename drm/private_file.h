/* Owner-only file writes and overflow-checked path joins for the session files the wrapper keeps in its base directory
 * (MUSIC_TOKEN, STOREFRONT_ID, drm-state). Header-only so tests/private_file_test.c can exercise them without Apple's
 * libraries. */
#ifndef ADAM_PRIVATE_FILE_H
#define ADAM_PRIVATE_FILE_H

#include <fcntl.h>
#include <stdio.h>
#include <sys/stat.h>
#include <string.h>
#include <unistd.h>
#ifdef _WIN32
#include <io.h>
#include <windows.h>
#endif

/* base + name in buf, or NULL when it does not fit: a truncated path would name a different file. */
static inline const char *adam_join_path(char *buf, size_t n, const char *base, const char *name)
{
    int w = snprintf(buf, n, "%s%s", base ? base : "", name);
    if (w < 0 || (size_t)w >= n) return NULL;
    return buf;
}

/* Opens path for writing, owner-only. A file an earlier version created with the default mode (0644) is brought down to
 * 0600 as well, so the session files stop being readable by other users. */
static inline FILE *adam_open_private(const char *path)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) return NULL;
#ifndef _WIN32
    if (fchmod(fd, 0600) != 0) perror("[!] adam_open_private: fchmod");
#endif
    FILE *fp = fdopen(fd, "w");
    if (!fp) close(fd);
    return fp;
}

/* Writes data to path so that a reader, or a crash, sees either the whole old file or the whole new one: an owner-only
 * temp file beside it is written and flushed to disk, then renamed over the target. Truncating the target first left an
 * empty MUSIC_TOKEN or STOREFRONT_ID after a kill or a full disk between the truncate and the write. Returns 0 on success. */
static inline int adam_write_private_atomic(const char *path, const char *data, size_t len)
{
    char tmp[1280];
    int w = snprintf(tmp, sizeof(tmp), "%s.tmp", path);
    if (w < 0 || (size_t)w >= sizeof(tmp)) return -1;
    FILE *fp = adam_open_private(tmp);
    if (!fp) return -1;
    int ok = (len == 0 || fwrite(data, 1, len, fp) == len) && fflush(fp) == 0;
#ifdef _WIN32
    ok = ok && _commit(_fileno(fp)) == 0;
#else
    ok = ok && fsync(fileno(fp)) == 0;
#endif
    if (fclose(fp) != 0) ok = 0;
    if (ok) {
#ifdef _WIN32
        ok = MoveFileExA(tmp, path, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) != 0;
#else
        ok = rename(tmp, path) == 0;
#endif
    }
    if (!ok) remove(tmp);
    return ok ? 0 : -1;
}

#endif
