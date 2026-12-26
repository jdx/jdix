/* Prints what a sandbox shows of a child of this program, and of the process whose
 * number is in the file `outside`. As `wait`, this is what it looks at, until its
 * input ends. */
#include <libproc.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/sysctl.h>
#include <sys/wait.h>
#include <unistd.h>

static char text[1 << 20];

static void look(const char *who, pid_t pid) {
  size_t size = sizeof text;
  int name[] = {CTL_KERN, KERN_PROCARGS2, pid};
  if (!sysctl(name, 3, text, &size, NULL, 0) && memmem(text, size, "jdix-test-word", 14))
    fprintf(stderr, "%s: arguments\n", who);
  if (proc_pidpath(pid, text, PROC_PIDPATHINFO_MAXSIZE) > 0) fprintf(stderr, "%s: path\n", who);
  if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, text, sizeof(struct proc_bsdinfo)) > 0)
    fprintf(stderr, "%s: details\n", who);
  int count = proc_listallpids(text, sizeof text);
  for (int i = 0; i < count; i++)
    if (((pid_t *)text)[i] == pid) fprintf(stderr, "%s: in the list\n", who);
}

/* Whether this shell command succeeds for the process. */
static int works(const char *command, pid_t pid) {
  snprintf(text, sizeof text, command, pid);
  return system(text) == 0;
}

int main(int argc, char **argv) {
  if (argc > 1 && !strcmp(argv[1], "wait")) {
    puts("ready");
    fflush(stdout);
    return read(0, text, 1);
  }
  char line[40] = "";
  FILE *file = fopen("outside", "r");
  pid_t outside = file && fgets(line, sizeof line, file) ? atoi(line) : 0;
  int input[2], output[2];
  if (outside <= 0 || pipe(input) || pipe(output)) return 2;
  pid_t child = fork();
  if (!child) {
    dup2(input[0], 0);
    dup2(output[1], 1);
    close(input[1]);
    execv(argv[0], (char *[]){argv[0], "wait", "jdix-test-word", NULL});
    _exit(9);
  }
  close(output[1]);
  if (child < 0 || read(output[0], line, 6) != 6) return 3;
  look("child", child);
  look("outside", outside);
  if (!kill(outside, 0)) fprintf(stderr, "outside: signals\n");
  /* The lowest one, since only root may raise it. */
  if (!setpriority(PRIO_PROCESS, outside, PRIO_MAX)) fprintf(stderr, "outside: priority\n");
  if (works("/usr/bin/pgrep -f jdix-test-word 2>/dev/null | /usr/bin/grep -qx %d", outside))
    fprintf(stderr, "outside: found by pgrep\n");
  if (works("cd \"$HOME\" && /usr/bin/sample %d 1 -file sample >/dev/null 2>&1 &&"
            " /usr/bin/grep -q 'Call graph' sample", outside))
    fprintf(stderr, "outside: sampled\n");
  size_t size = sizeof text;
  if (!sysctlbyname("net.inet.tcp.pcblist_n", text, &size, NULL, 0))
    fprintf(stderr, "outside: sockets\n");
  close(input[1]);
  waitpid(child, NULL, 0);
  fprintf(stderr, "done\n");
  return 1;
}
