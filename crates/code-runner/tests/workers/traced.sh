#!/bin/sh
# Is traced by a process that it started, then sends every frame back. In Perl for its `syscall`,
# with the numbers of x86_64: 157 is prctl, 101 is ptrace.
[ "$1" = subprocess ] || exit 0
exec perl -e '
  pipe(my $ready, my $done);
  syscall(157, 0x59616d61, -1, 0, 0, 0);    # PR_SET_PTRACER, PR_SET_PTRACER_ANY
  my $worker = $$;
  if (!fork) {
    syscall(112);                           # setsid
    alarm 30;                               # in case nothing kills it
    my $failed = syscall(101, 0x4206, $worker, 0, 0);    # PTRACE_SEIZE
    syswrite($done, "traced") unless $failed;
    close($_) for $ready, $done, *STDIN, *STDOUT;
    sleep;
  }
  close($done);
  sysread($ready, my $answer, 6) or exit 77;
  close($ready);
  exec "/bin/cat";
'
