/* The compat build (cargo feature `compat`): glibc 2.38 added C23 variants
 * of the strto* functions, and GCC 14's libstdc++ (linked statically, with
 * ONNX Runtime) calls them. Older glibc doesn't have them, so they're
 * provided here, forwarding to the classic functions (the C23 ones also take
 * a "0b" prefix with base 0 or 2, which libstdc++'s calls don't rely on).
 *
 * No <stdlib.h>: with glibc 2.38+ headers it would redirect strtol itself to
 * __isoc23_strtol, and these would call themselves. */
extern long strtol(const char *s, char **end, int base);
extern unsigned long strtoul(const char *s, char **end, int base);
extern long long strtoll(const char *s, char **end, int base);
extern unsigned long long strtoull(const char *s, char **end, int base);

long __isoc23_strtol(const char *s, char **end, int base) { return strtol(s, end, base); }
unsigned long __isoc23_strtoul(const char *s, char **end, int base) { return strtoul(s, end, base); }
long long __isoc23_strtoll(const char *s, char **end, int base) { return strtoll(s, end, base); }
unsigned long long __isoc23_strtoull(const char *s, char **end, int base) { return strtoull(s, end, base); }
