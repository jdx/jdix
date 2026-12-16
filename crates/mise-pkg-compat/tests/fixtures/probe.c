#include <net/if.h>
#include <string.h>
#include <stdlib.h>
#include <stdio.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

extern int fixture_value(void);

int main(void) {
  struct if_nameindex *interfaces = if_nameindex();
  if (!interfaces || !interfaces[0].if_name ||
      strcmp(interfaces[0].if_name, "lo") || interfaces[1].if_name ||
      !getenv("HOME") || strcmp(getenv("HOME"), "/tmp") ||
      getenv("PATH") || !access("/etc/passwd", F_OK)) {
    return 2;
  }
  if_freenameindex(interfaces);
  printf("value=%d\n", fixture_value());
  fflush(stdout);

  pid_t pid = fork();
  if (pid < 0) {
    return 1;
  }
  if (pid == 0) {
    execl("/child", "child", (char *)NULL);
    _exit(1);
  }

  int status;
  if (waitpid(pid, &status, 0) < 0) {
    return 1;
  }
  return WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 0 : 1;
}
