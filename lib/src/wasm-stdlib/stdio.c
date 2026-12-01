// Scanner-oriented stdio compatibility functions. Formatting writes to memory,
// while stream operations intentionally perform no I/O.

#include <stdint.h>
#include <stdio.h>

// Parses a decimal number, saturating at `INT32_MAX`.
static const char *parse_number(const char *p, int *result) {
  int n = 0;
  for (; *p >= '0' && *p <= '9'; p++) {
    n = n > (INT32_MAX - 9) / 10 ? INT32_MAX : n * 10 + (*p - '0');
  }
  *result = n;
  return p;
}

// Supports the `-` and `0` flags, field widths, precision for strings, and the
// `s`, `c`, `d`, `i`, `u`, `x`, `X`, `p`, `zu`, and `%` conversions. Other
// conversions are written as-is, without consuming an argument.
int vsnprintf(char *restrict buffer, size_t buffsz, const char *restrict format, va_list args) {
  if (!buffer || buffsz == 0 || !format) return -1;

  size_t pos = 0;
  long long total = 0;
  for (const char *p = format; *p; p++) {
    // Each iteration writes `len` characters of `str`, padded to `width`.
    char temp[24];
    const char *str = p;
    int len = 1;
    int width = 0;
    char pad = ' ';
    bool left_justify = false;

    if (*p == '%' && *++p != '%') {
      for (;; p++) {
        if (*p == '-') left_justify = true;
        else if (*p == '0') pad = '0';
        else if (*p != '+' && *p != ' ' && *p != '#') break;
      }
      if (left_justify) pad = ' ';

      p = parse_number(p, &width);

      int precision = -1;
      if (*p == '.') p = parse_number(p + 1, &precision);

      // Stop at an incomplete conversion, rather than reading past the end.
      if (!*p) break;

      // Numeric conversions set a nonzero base.
      size_t value = 0;
      unsigned base = 0;
      bool negative = false;
      switch (*p) {
        case 's':
          str = va_arg(args, const char *);
          if (!str) str = "(null)";
          for (len = 0; len != precision && str[len]; len++);
          break;
        case 'c':
          // Omit NUL characters, which would otherwise truncate the output.
          temp[0] = (char)va_arg(args, int);
          str = temp;
          len = temp[0] != '\0';
          break;
        case 'd':
        case 'i': {
          int n = va_arg(args, int);
          negative = n < 0;
          value = negative ? 0 - (size_t)n : (size_t)n;
          base = 10;
          break;
        }
        case 'u':
          value = va_arg(args, unsigned int);
          base = 10;
          break;
        case 'x':
        case 'X':
          value = va_arg(args, unsigned int);
          base = 16;
          break;
        case 'p':
          value = (uintptr_t)va_arg(args, void *);
          base = 16;
          break;
        case 'z':
          if (p[1] == 'u') {
            p++;
            value = va_arg(args, size_t);
            base = 10;
            break;
          }
          // fall through
        default:
          temp[0] = '%';
          temp[1] = *p;
          str = temp;
          len = 2;
          break;
      }

      if (base) {
        char *end = temp + sizeof(temp);
        char *start = end;
        do {
          unsigned digit = value % base;
          char c = "0123456789abcdef"[digit];
          if (*p == 'X' && digit > 9) c -= 'a' - 'A';
          *--start = c;
          value /= base;
        } while (value);
        if (negative) *--start = '-';
        if (*p == 'p') {
          *--start = 'x';
          *--start = '0';
        }
        str = start;
        len = end - start;
      }
    }

    // Count every character, but only write until the buffer is full.
    int padding = width > len ? width - len : 0;
    total += len + padding;
    for (int i = 0; i < len + padding && pos < buffsz - 1; i++) {
      int j = left_justify ? i : i - padding;
      buffer[pos++] = j >= 0 && j < len ? str[j] : pad;
    }
  }

  buffer[pos] = '\0';
  return total > INT32_MAX ? -1 : (int)total;
}

int snprintf(char *restrict buffer, size_t buffsz, const char *restrict format, ...) {
  va_list args;
  va_start(args, format);
  int result = vsnprintf(buffer, buffsz, format, args);
  va_end(args);
  return result;
}

int fclose(FILE *stream) {
  return 0;
}

FILE* fdopen(int fd, const char *mode) {
  return 0;
}

int fputc(int c, FILE *stream) {
  return c;
}

int fputs(const char *restrict str, FILE *restrict stream) {
  return 0;
}

size_t fwrite(const void *restrict buffer, size_t size, size_t nmemb, FILE *restrict stream) {
  return size * nmemb;
}

int fprintf(FILE *restrict stream, const char *restrict format, ...) {
  return 0;
}
