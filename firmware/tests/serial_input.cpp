#include <cassert>
#include <cstring>
#include "../luminode/serial_input.h"

int main() {
  SerialInput input;
  for (int i = 0; i < 239; ++i) assert(input.push('a') == SerialInput::MORE);
  assert(input.push('\n') == SerialInput::READY);
  assert(std::strlen(input.line) == 239);
  for (int i = 0; i < 239; ++i) input.push('a');
  assert(input.push('b') == SerialInput::TOO_LONG);
  for (char c : "{}") assert(input.push(c) == SerialInput::MORE);
  assert(input.push('\n') == SerialInput::MORE);
  input.push('{');
  assert(input.push('\0') == SerialInput::INVALID);
  assert(input.push('\n') == SerialInput::MORE);
  input.push('{');
  input.push('}');
  input.push('\r');
  assert(input.push('\n') == SerialInput::READY);
  assert(std::strcmp(input.line, "{}") == 0);
  assert(validHex("aB2190"));
  assert(!validHex("2go000"));
}
