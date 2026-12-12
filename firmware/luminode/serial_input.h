#pragma once

#include <stdint.h>

// State must survive a pause between USB packets, including while
// discarding the remainder of a rejected line.
struct SerialInput {
  enum Result : uint8_t { MORE, READY, INVALID, TOO_LONG };
  char line[240];  // Maximum 239 bytes plus NUL. A frame is ~222 bytes.
  uint8_t length = 0;
  bool discarding = false;

  Result push(char c) {
    if (c == '\n') {
      line[length] = '\0';
      bool ready = length != 0 && !discarding;
      length = 0;
      discarding = false;
      return ready ? READY : MORE;
    }
    if (discarding || c == '\r') return MORE;
    if (c == '\0' || length >= sizeof(line) - 1) {
      discarding = true;
      return c == '\0' ? INVALID : TOO_LONG;
    }
    line[length++] = c;
    return MORE;
  }
};

inline bool validHex(const char* s) {
  for (; *s; ++s) {
    char c = *s;
    if (!(c >= '0' && c <= '9') && !(c >= 'a' && c <= 'f') &&
        !(c >= 'A' && c <= 'F')) return false;
  }
  return true;
}
