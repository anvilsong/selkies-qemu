// SPDX-License-Identifier: Apache-2.0

#include "logging.h"

#include <errno.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static pthread_mutex_t g_log_lock = PTHREAD_MUTEX_INITIALIZER;
static FILE *g_log_file;
static char *g_log_path;
static size_t g_log_size;
static size_t g_log_limit = SELKIES_LOG_MAX_BYTES;

static void close_locked(void) {
    if (g_log_file) fclose(g_log_file);
    g_log_file = NULL;
    free(g_log_path);
    g_log_path = NULL;
    g_log_size = 0;
}

static int open_existing_locked(void) {
    g_log_file = fopen(g_log_path, "a");
    if (!g_log_file) return -1;
    if (fseeko(g_log_file, 0, SEEK_END) != 0) return -1;
    off_t end = ftello(g_log_file);
    if (end < 0) return -1;
    g_log_size = (size_t)end;
    return 0;
}

static int rotate_locked(void) {
    if (!g_log_path) return -1;
    if (g_log_file) fclose(g_log_file);
    g_log_file = NULL;
    size_t n = strlen(g_log_path) + 3;
    char *backup = malloc(n);
    if (!backup) return -1;
    snprintf(backup, n, "%s.1", g_log_path);
    if (remove(backup) != 0 && errno != ENOENT) {
        free(backup);
        open_existing_locked();
        return -1;
    }
    if (rename(g_log_path, backup) != 0 && errno != ENOENT) {
        free(backup);
        open_existing_locked();
        return -1;
    }
    free(backup);
    g_log_size = 0;
    return open_existing_locked();
}

int selkies_log_open_limit(const char *path, size_t max_bytes) {
    if (!path || !*path || max_bytes < 1024) {
        errno = EINVAL;
        return -1;
    }
    pthread_mutex_lock(&g_log_lock);
    close_locked();
    g_log_path = strdup(path);
    g_log_limit = max_bytes;
    int rc = g_log_path ? open_existing_locked() : -1;
    if (rc == 0 && g_log_size >= g_log_limit) rc = rotate_locked();
    if (rc != 0) close_locked();
    pthread_mutex_unlock(&g_log_lock);
    return rc;
}

int selkies_log_open(const char *path) { return selkies_log_open_limit(path, SELKIES_LOG_MAX_BYTES); }

void selkies_log_close(void) {
    pthread_mutex_lock(&g_log_lock);
    close_locked();
    g_log_limit = SELKIES_LOG_MAX_BYTES;
    pthread_mutex_unlock(&g_log_lock);
}

void selkies_log(const char *format, ...) {
    va_list ap;
    va_start(ap, format);
    pthread_mutex_lock(&g_log_lock);
    FILE *out = g_log_file ? g_log_file : stderr;
    if (g_log_file) {
        va_list measure;
        va_copy(measure, ap);
        int bytes = vsnprintf(NULL, 0, format, measure);
        va_end(measure);
        if (bytes > 0 && g_log_size > 0 && g_log_size + (size_t)bytes > g_log_limit) {
            rotate_locked();
            out = g_log_file ? g_log_file : stderr;
        }
    }
    va_list copy;
    va_copy(copy, ap);
    int written = vfprintf(out, format, copy);
    va_end(copy);
    fflush(out);
    if (out == g_log_file && written > 0) g_log_size += (size_t)written;
    pthread_mutex_unlock(&g_log_lock);
    va_end(ap);
}
