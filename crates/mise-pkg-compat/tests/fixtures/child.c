#include <stdio.h>

int main(void) {
  puts("child");
  int byte;
  while ((byte = getchar()) != EOF) {
    putchar(byte);
  }
  return ferror(stdin) || ferror(stdout);
}
