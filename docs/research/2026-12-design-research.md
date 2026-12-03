# Design research, December 2026

Three research passes looked for the best simple, fast, modern design for each ferrite subsystem. This file records what each one found and what ferrite adopts. Every claim links its source. A separate critique pass reviews the resulting plan before it is built (see `smp-plan.md`).

The machine is an Intel i7-13700 (Raptor Lake, family 6 model 0xB7): 8 P-cores with Hyper-Threading and 8 E-cores, 24 threads, one NUMA node. Not affected by Meltdown, MDS, L1TF, Retbleed, MMIO stale data, GDS, TAA or ITS. It does need eIBRS with BHI_DIS_S and, because of the E-cores, VERW on return to user for RFDS ([kernel docs](https://docs.kernel.org/7.2/_sources/admin-guide/hw-vuln/reg-file-data-sampling.rst.txt), [BHI_DIS_S patch](https://github.molgen.mpg.de/mariux64/linux/commit/2bb69f5fc72183e1c62547d900f560d0e9334925)).

## Memory

| Layer | Today | Adopt | Why |
|---|---|---|---|
| Page faults | one per-process spinlock held while allocating and zeroing | per-process lock taken as reader, a lock per page-table page, zero before locking; later the CortenMM design | Linux's per-VMA locks sped up 100-thread app launch by up to 20% ([v3](https://lists.infradead.org/pipermail/linux-arm-kernel/2023-February/814343.html)); CortenMM beat Linux single-threaded on 4 of 5 benchmarks and scaled 33x better at 384 cores in 8,028 lines of Rust ([SOSP'25](https://zhou-diyu.github.io/files/cortenmm-sosp25.pdf)) |
| Kernel heap | 8 power-of-two classes, one global lock | per-CPU "sheaves" (Bonwick magazines) over slabs, more size classes, empty slabs returned | Linux made sheaves its only per-CPU slab layer in 7.0 ([pull](https://lkml.iu.edu/hypermail/linux/kernel/2602.1/02479.html)); magazines halved alloc/free cost and scaled linearly to 16 CPUs ([Bonwick 2001](https://www.usenix.org/legacy/event/usenix01/full_papers/bonwick/bonwick.pdf)). Watch the cross-CPU free pattern that cut one storage benchmark from 36M to 13M IOPS ([report](https://lkml.iu.edu/2602.3/00000.html)) |
| Page allocator | buddy, one global lock, per-CPU order-0 cache | LLFree-style lock-free bitmap allocator (512-bit bitmap + counter per 2 MiB block, 64 MiB groups reserved per CPU) with the per-CPU cache kept in front; kernel/user tagging per group | Up to 88% faster concurrent 4 KiB and 98% faster 2 MiB allocation than Linux; Linux's cache still won on single-page reuse, 112 ns vs 183 ns ([ATC'23](https://www.usenix.org/system/files/atc23-wrenger.pdf), [llfree-rs](https://github.com/luhsra/llfree-rs)). Linux's own grouping fails often enough that it added `defrag_mode` ([Weiner](https://lkml.indiana.edu/2503.1/08043.html)) |
| Zeroing | `rep stosq` at fault | `rep stosb` up to 2 MiB in one run; non-temporal stores and a pre-zeroed pool only for 1 GiB | One sequential clear of a huge page went from 11.76 to 25.34 GB/s ([Arora v11](https://lkml.iu.edu/2601.0/06689.html)); `movnti` wins only at 1 GB sizes ([table](https://lkml.iu.edu/hypermail/linux/kernel/2206.1/04890.html)); FreeBSD dropped background zeroing ([D7714](https://reviews.freebsd.org/D7714)) |
| Huge pages | 2 MiB THP for private anonymous memory | add 16K/64K at fault time and a 1 GiB pool reserved at boot for `MAP_HUGETLB` | CUDA pinned memory uses order ≤10 pages ([nv-vm.c](https://github.com/NVIDIA/open-gpu-kernel-modules/blob/main/kernel-open/nvidia/nv-vm.c)), so dependable 2–4 MiB allocations matter most |

## Scheduling, locking, futexes, timers, paths

- **Run queues:** one per CPU, EEVDF-lite (virtual runtime, lag, virtual deadline) ([EEVDF docs](https://docs.kernel.org/7.2/scheduler/sched-eevdf.html)). Wake placement follows Linux's ITMT order on hybrid parts: idle whole P-core, then E-core, then a P-core sibling ([LPC 2022](https://www.linuxplumbersconf.org/event/16/contributions/1275/attachments/995/2000/Brown-Neri%20LPC%202022.09.13%20Linux%20Intel-Hybrid%20Scheduling.pdf)). Remote wakeups go on a lock-free per-CPU list ([TTWU_QUEUE](https://lkml.iu.edu/hypermail/linux/kernel/2006.0/00324.html)); idle CPUs MWAIT on their need-resched flag so wakers skip the IPI ([TIF_POLLING](https://lkml.iu.edu/hypermail/linux/kernel/2406.2/06046.html)).
- **Locks:** ticket spinlocks, per-CPU data through GS, seqcounts for clock and dentries, and quiescent-state RCU ([Asterinas RCU](https://docs.rs/crate/ostd/0.18.0/source/src/sync/rcu/mod.rs), [qspinlock](https://rdmsr.github.io/writing/qspinlocks)).
- **Futex:** a per-process hash for private futexes as in Linux 6.16 ([pull](https://lkml.indiana.edu/hypermail/linux/kernel/2505.3/00381.html)), a global hash for shared ones, and waiters on the waiting task's stack. Three bugs to fix now:
  - every waiter joins one global wait queue;
  - user memory is read under a spinlock with interrupts off;
  - requeue drops the lock between compare and move.
- **Timers:** per-CPU, intrusive timer nodes in a sorted tree; no allocation per sleep ([timer wheel rework](https://lkml.rescloud.iu.edu/1606.3/00396.html), [hrtimers](https://docs.kernel.org/6.14/timers/hrtimers.html)).
- **Path lookup:** an RCU-walk dentry cache with negative entries ([path-lookup](https://www.kernel.org/doc/Documentation/filesystems/path-lookup.rst)). Asterinas lost about 20–25% on open and stat without one ([paper](https://arxiv.org/html/2506.03876v1)).
- **FPU:** restore lazily at return to user (`TIF_NEED_FPU_LOAD`, Linux 5.2) ([commit](https://lkml.indiana.edu/1904.1/05855.html)).

## IPC and events

- **Wait queues:** entries carry a wake callback, an exclusive flag and a poll key; registration is an RAII guard ([wait.c](https://stuff.mit.edu/afs/sipb.mit.edu/contrib/linux/kernel/sched/wait.c)).
- **epoll:** callback-driven ready list instead of rescanning the interest set ([eventpoll.c](https://android.googlesource.com/kernel/common/+/refs/heads/upstream-master/fs/eventpoll.c)). The research found two bugs to fix:
  - ferrite holds a strong `File` reference, so closing a watched pipe never delivers EOF;
  - EPOLLET is ignored, and tokio/mio registers everything edge-triggered ([mio](https://raw.githubusercontent.com/tokio-rs/mio/master/src/sys/unix/selector/epoll.rs)).
- **AF_UNIX:** stream data in a byte ring with fds and credentials in a side queue keyed by stream offset, as in Asterinas ([connected.rs](https://github.com/asterinas/asterinas/blob/main/kernel/core/src/net/socket/unix/stream/connected.rs)). Datagram limits follow Linux. SCM_RIGHTS cycle collection uses the 2024 Tarjan-based collector design ([LWN](https://lwn.net/Articles/960963/)). No MSG_OOB.
- **Pipes:** separate reader and writer queues, and writers are woken only when the pipe was full ([commit](https://android-kvm.googlesource.com/linux/+/3a34b13a88caeb2800ab44a4918f230041b37dd9)). splice, vmsplice and tee are plain copies.
- **io_uring:** return ENOSYS. libuv falls back cleanly ([linux.c](https://raw.githubusercontent.com/libuv/libuv/v1.x/src/unix/linux.c)), and Google disabled it in production after 60% of kCTF exploits used it ([oss-sec](https://openwall.com/lists/oss-security/2023/06/17/2)).
- **TCP/IP:** smoltcp in a thin fork with a 64 KiB-MTU loopback, as Asterinas does ([loopback.rs](https://github.com/asterinas/asterinas/blob/main/kernel/libs/aster-bigtcp/src/device/loopback.rs)). There is no TCP loopback bypass; Linux dropped "TCP friends" ([thread](https://lists.openwall.net/netdev/2012/09/17/83)).
