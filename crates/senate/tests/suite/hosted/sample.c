// macOS process accounting for fixture PIDs passed by the integration test.
#include <libproc.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <mach/mach_time.h>

int main(int argc, char **argv) {
    unsigned long long cpu = 0, idle = 0, interrupts = 0, rss = 0, footprint = 0, fds = 0;
    mach_timebase_info_data_t clock;
    mach_timebase_info(&clock);
    for (int i = 1; i < argc; i++) {
        int pid = atoi(argv[i]);
        struct rusage_info_v0 u;
        if (pid <= 1 || proc_pid_rusage(pid, RUSAGE_INFO_V0, (rusage_info_t *)&u)) {
            perror("proc_pid_rusage");
            return 1;
        }
        cpu += u.ri_user_time + u.ri_system_time;
        idle += u.ri_pkg_idle_wkups;
        interrupts += u.ri_interrupt_wkups;
        rss += u.ri_resident_size;
        footprint += u.ri_phys_footprint;
        struct proc_fdinfo buf[16384];
        int n = proc_pidinfo(pid, PROC_PIDLISTFDS, 0, buf, sizeof(buf));
        if (n <= 0 || n == sizeof(buf)) {
            perror("proc_pidinfo");
            return 1;
        }
        fds += n / sizeof(*buf);
    }
    printf("cpu_ns=%llu idle=%llu interrupts=%llu rss=%llu footprint=%llu fds=%llu\n",
        cpu * clock.numer / clock.denom, idle, interrupts, rss, footprint, fds);
}
