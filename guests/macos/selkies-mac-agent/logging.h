// SPDX-License-Identifier: Apache-2.0

#ifndef SELKIES_LOGGING_H
#define SELKIES_LOGGING_H

#include <stddef.h>

#define SELKIES_LOG_MAX_BYTES (5u * 1024u * 1024u)

int selkies_log_open(const char *path);
int selkies_log_open_limit(const char *path, size_t max_bytes);
void selkies_log_close(void);
void selkies_log(const char *format, ...) __attribute__((format(printf, 1, 2)));

#endif  // SELKIES_LOGGING_H
