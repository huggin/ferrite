# SMP plan (draft for critique)

This plan takes ferrite from one CPU to all 24 threads of the i7-13700 while it stays as fast as or faster than Linux. It is assembled from `2026-12-design-research.md`. Each step lands with a test, and `compare.sh` plus `bench.sh` must still pass and not regress.

1. **Bring up the other CPUs.**
   - **What:** start the application processors with INIT-SIPI-SIPI from a low-memory trampoline.
   - **Per-CPU state:** each CPU gets its own `PerCpu`, GDT, TSS, IDT load, x2APIC, TSC-deadline timer, `TSC_AUX = cpu id` (for vDSO getcpu), FSGSBASE/SMEP/SMAP/PCID/XSAVE, and a 64 KiB boot stack.
   - **Topology:** CPUID leaf 0x1A gives core type (P or E), and leaf 0x1F gives SMT siblings.
   - **Test:** under QEMU `-smp 4`, every CPU reports in and idles.
2. **Locks and per-CPU primitives.**
   - **What:** a ticket spinlock replaces the test-and-set lock while keeping the IRQ-saving API.
   - **Also:** `preempt_disable`-style per-CPU access, an IPI layer (reschedule, TLB shootdown, call-function), and TLB shootdown for munmap/mprotect/COW across the CPUs where an mm is active (a per-mm CPU mask).
   - **PCID:** per-CPU PCID assignment with a generation counter, replacing global PCIDs.
3. **Scheduler.**
   - **Run queues:** one per CPU, EEVDF-lite with vruntime, lag and deadline in a BTree; base slice 2.8 ms.
   - **Wakeups:** placement in ITMT order (idle P-core, then E-core, then P sibling), a lock-free remote wake list, and MWAIT idle polling on the need-resched flag.
   - **Balancing:** idle CPUs pull from the busiest queue.
   - **Syscalls:** `sched_setaffinity`, `sched_getaffinity` and `getcpu` become real.
   - **Test:** a thread-ping-pong and fairness microbenchmark against Linux at `-smp 4` and `-smp 8`.
4. **Wait queues and epoll.**
   - **Wait queues:** callback entries with an exclusive flag, a poll key and RAII registration.
   - **epoll:** callback-driven with a ready list, weak file references, EPOLLET, EPOLLONESHOT and EPOLLEXCLUSIVE.
   - **Fixes:** the two epoll bugs. Pipes get split reader/writer queues.
5. **Futex rework.** Per-process hash for private futexes and a global hash for shared ones. Waiters live on the stack. Requeue becomes atomic, user memory is read with faults disabled and retried, and `futex_waitv` is added.
6. **Memory for SMP.**
   - **Faults:** mm lock taken as reader, a lock per page-table page, zeroing before locking.
   - **Allocators:** per-CPU sheaves for the heap; LLFree-style page allocator with kernel/user groups; `rep stosb` zeroing.
7. **Timers and FPU.** Per-CPU intrusive timers. FPU restore deferred to return to user. Mitigations: eIBRS with BHI_DIS_S, and VERW on exit only when running on an E-core.
8. **Dentry cache.** Quiescent-state RCU, then an RCU-walk dentry cache with capped negative entries.

Open questions for the critique:
- Is the order right, given that CUDA (many threads, futex-heavy, GPU interrupts) is the driving workload?
- Which of these does a 24-thread desktop actually need, and which are cargo-culted from servers?
- Where is the plan more complex than the gain justifies?
