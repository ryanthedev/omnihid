#pragma once
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>

/* Keep the real libc formatter and check the destination bound at the call
 * site. Darwin's snprintf macro otherwise adds an unevaluated constant
 * ternary in __builtin_object_size to every firmware branch report.
 * Permit a test to inject a formatter error or truncation on a chosen call. */
static int format_calls, format_fault_call, format_fault_result;
static int checked_format(char *dst, size_t capacity, size_t bound, const char *fmt, ...)
    __attribute__((format(printf, 4, 5)));
static int checked_format(char *dst, size_t capacity, size_t bound, const char *fmt, ...)
{
    if (capacity > bound) abort();
    va_list args;
    va_start(args, fmt);
    int n = vsnprintf(dst, capacity, fmt, args);
    va_end(args);
    if (++format_calls == format_fault_call) {
        if (capacity) dst[0] = '\0';
        return format_fault_result;
    }
    return n;
}

#undef snprintf
#define snprintf(dst, cap, ...) checked_format(dst, cap, __builtin_object_size(dst, 1), __VA_ARGS__)
