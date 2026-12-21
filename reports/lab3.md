# 实验三：进程管理（ch5）

> 报告落在仓库 `reports/lab3.md`，`ch5` 分支要求 `lab1.md`、`lab2.md`、`lab3.md` 三份。
> 代码片段请与你 `os/src/` 里的实际实现核对一遍再交。

---

## 1. 实验内容

本章把系统从「静态加载的批处理」推进到「运行时按需创建进程」，需要：

| 类别 | 内容 |
|---|---|
| 迁移 | `sys_get_time`(169)、`sys_mmap`(222)、`sys_munmap`(215) 适配新的进程结构。**本章起不再维护 `sys_trace`** |
| 新增 | `sys_spawn`(400)：新建子进程执行目标程序，返回子 PID，无效文件名返回 −1 |
| 新增 | `sys_set_priority`(140)：把当前进程优先级设为 `prio`，`prio >= 2` 返回 `prio`，否则 −1 |
| 新增 | stride 调度：调度器按 stride 最小选择进程，`pass = BIG_STRIDE / priority` |

## 2. 实验环境

Docker 镜像 `ubuntu:24.04`；QEMU 8.2.2；Rust `nightly-2024-05-02`，target `riscv64gc-unknown-none-elf`；固件 RustSBI 0.4.1。

---

## 3. 设计

### 3.1 迁移三函数：从 TaskManager 包装改为 TaskControlBlock 方法

ch4 里 `mmap` / `munmap` 挂在 `TASK_MANAGER` 上，因为那时 TCB 是 `Copy` 的定长数组元素。ch5 的 TCB 已经变成 `Arc<TaskControlBlock>`，且内存操作都以方法形式挂在 TCB 上（如 `change_program_brk`），于是照同样的模式：

```rust
impl TaskControlBlock {
    pub fn mmap(&self, start: usize, len: usize, prot: usize) -> isize {
        let mut inner = self.inner_exclusive_access();
        ...
    }
}
```

syscall 层只是一行转调：`current_task().unwrap().mmap(...)`。

`sys_get_time` 跨页处理沿用 ch4：用 `translated_byte_buffer` 把 `TimeVal` 的 16 字节切成多片逐片写入。

### 3.2 spawn 与 fork 的区别

| | fork | spawn |
|---|---|---|
| 地址空间 | `MemorySet::from_existed_user` 复制父进程 | `MemorySet::from_elf` 全新构建 |
| TrapContext | 复制父进程的，只改 `kernel_sp` | 整份 `app_init_context(entry_point, user_sp, ...)` |
| 初始值 | 沿用父进程 `base_size` / `heap_bottom` / `program_brk` | 都是新进程的 `user_sp` |
| 父子关系 | 都要 `parent = Some(Arc::downgrade(self))` 并 push 进 `children` |

一句话：**spawn 省掉了复制地址空间这一步**，这是它与 fork+exec 的本质区别。

### 3.3 stride 调度

每个进程维护三个量：

| 字段 | 含义 | 初值 |
|---|---|---|
| `stride` | 已运行的「长度」，调度时比较的对象 | 0 |
| `priority` | 优先级，`>= 2` | 16 |
| `pass` | 每次被调度后 stride 的增量，`= BIG_STRIDE / priority` | `BIG_STRIDE / 16` |

调度逻辑：从就绪队列里**选出 stride 最小的进程**，把它取走后 `stride += pass`。这里直接暴力扫描即可（队里只有几十个进程）。

`BIG_STRIDE` 取 `1 << 32`：足够大以压低整数除法的取整误差（`BIG_STRIDE / prio` 对 5~16 的优先级都不整除，余数最多影响 1/BIG_STRIDE 量级），又不会在测试规模内让 `stride` 累加溢出（`usize` 为 64 位）。

优先级小于 2 时 `pass > BIG_STRIDE / 2`，会破坏下面问答里「stride 极差不超过 BigStride/2」的不变式，所以 `set_priority` 直接拒绝 `< 2` 的输入。

---

## 4. 关键实现

### 4.1 spawn

```rust
pub fn spawn(self: &Arc<Self>, elf_data: &[u8]) -> Arc<TaskControlBlock> {
    let mut parent_inner = self.inner_exclusive_access();

    let (memory_set, user_sp, entry_point) = MemorySet::from_elf(elf_data);
    let trap_cx_ppn = memory_set
        .translate(VirtAddr::from(TRAP_CONTEXT_BASE).into())
        .unwrap()
        .ppn();

    let pid = pid_alloc();
    let kernel_stack = kstack_alloc();
    let kernel_stack_top = kernel_stack.get_top();

    let task = Arc::new(TaskControlBlock {
        pid,
        kernel_stack,
        inner: unsafe {
            UPSafeCell::new(TaskControlBlockInner {
                trap_cx_ppn,
                base_size: user_sp,
                task_cx: TaskContext::goto_trap_return(kernel_stack_top),
                task_status: TaskStatus::Ready,
                memory_set,
                parent: Some(Arc::downgrade(self)),
                children: Vec::new(),
                exit_code: 0,
                heap_bottom: user_sp,
                program_brk: user_sp,
                stride: 0,
                priority: 16,
                pass: BIG_STRIDE / 16,
            })
        },
    });

    let trap_cx = task.inner_exclusive_access().get_trap_cx();
    *trap_cx = TrapContext::app_init_context(
        entry_point,
        user_sp,
        KERNEL_SPACE.exclusive_access().token(),
        kernel_stack_top,
        trap_handler as usize,
    );

    parent_inner.children.push(task.clone());
    task
}
```

`sys_spawn`：

```rust
pub fn sys_spawn(path: *const u8) -> isize {
    let task = current_task().unwrap();
    let path = translated_str(current_user_token(), path);
    if let Some(data) = get_app_data_by_name(path.as_str()) {
        let new_task = task.spawn(data);
        let pid = new_task.pid.0;
        add_task(new_task);
        pid as isize
    } else {
        -1
    }
}
```

### 4.2 stride 调度

```rust
impl TaskManager {
    pub fn fetch(&mut self) -> Option<Arc<TaskControlBlock>> {
        if self.ready_queue.is_empty() {
            return None;
        }
        let mut best = 0usize;
        let mut best_stride = usize::MAX;
        for (i, task) in self.ready_queue.iter().enumerate() {
            let s = task.inner_exclusive_access().stride;
            if s < best_stride {
                best_stride = s;
                best = i;
            }
        }
        let task = self.ready_queue.remove(best).unwrap();
        let mut inner = task.inner_exclusive_access();
        inner.stride += inner.pass;
        Some(task)
    }
}
```

### 4.3 set_priority

```rust
pub fn set_priority(&self, prio: isize) -> isize {
    if prio < 2 {
        return -1;
    }
    let mut inner = self.inner_exclusive_access();
    inner.priority = prio as usize;
    inner.pass = BIG_STRIDE / prio as usize;
    prio
}
```

---

## 5. 测试结果

本地评测：

```
make -C ci-user test CHAPTER=5
...
Test passed: 15/15
```

包括前向兼容测例（ch2b~ch4 全部）与本章新增测例。

**stride 公平性**（`ch5_stride` 的输出）：

```
priority = 5,  exitcode = 18356000, ratio = 3671200
priority = 6,  exitcode = 22321600, ratio = 3720266
priority = 7,  exitcode = 26164800, ratio = 3737828
priority = 8,  exitcode = 29761600, ratio = 3720200
priority = 9,  exitcode = 33116800, ratio = 3679644
priority = 10, exitcode = 36925600, ratio = 3692560
```

`ratio = exitcode / priority` 都在 367~374 万之间，判据

```
max(ratio) / min(ratio) = 3737828 / 3671200 = 1.018 < 1.5
```

满足要求，说明各进程获得的 CPU 时间与优先级成正比。

**spawn**：`ch5_spawn0` 输出 `Test spawn0 OK!`，PID 3–55 正常分配；`ch5_spawn1` 的 `wait` / `waitpid` 均通过。

---

## 6. 遇到的问题

**一、测试假绿。** 未实现 `spawn` 时 `ch5_usertest` 也打印 `ch5 Usertests passed!`。原因是它只做：

```rust
pid[i] = spawn(test);
...
let wait_pid = waitpid(pid[i] as usize, &mut xstate);
assert_eq!(pid[i], wait_pid);
```

`spawn` 返回 −1 时，`waitpid` 收到 `usize::MAX`，内核转成 `isize` 恰好是 −1（「任意子进程」），而该进程没有子进程，于是返回 −1，`assert_eq!(-1, -1)` 成立。判别标志是日志里出现 `Process -1`；实现 `spawn` 后才会是真实 PID。

**二、把字段定义写进了 `impl` 块。** `impl TaskControlBlockInner { ... }` 里只能放方法，字段要在 `pub struct TaskControlBlockInner { ... }` 里。Rust 报的是 `visibility pub is not followed by an item`，并连带一堆 `no field stride`。

**三、`#![deny(missing_docs)]`。** 重写 `impl TaskManager` 时原方法上的 `///` 被一并删掉，编译直接失败，补回即可。

---

## 7. 问答题

### 7.1 8 bit、`BigStride = 255`、`pass = 10`，p1.stride = 255、p2.stride = 250，p2 执行一个时间片后，下一次轮到 p1 吗？

**不会。** 按算法 `p2.stride = 250 + 10 = 260`，以 8 位无符号存储会回绕成 `260 mod 256 = 4`。此时比较 255 与 4，直接按无符号比较会选 4，即 **p2 又被选中**，p1 被饿住。

本质：`stride` 是用环形空间表示的，简单的大小比较在跨越 `BigStride` 时失效，需要「环绕比较」。

### 7.2 为什么在优先级都 ≥ 2 且不考虑溢出时，有 `STRIDE_MAX − STRIDE_MIN ≤ BigStride / 2`？

用不变式归纳：

设 `R = STRIDE_MAX − STRIDE_MIN`。初始所有 stride 为 0，`R = 0 ≤ BigStride/2`。

假设当前 `R ≤ BigStride/2`。调度时取最小者 `m`，加 `pass ≤ BigStride/2`（因为 `priority ≥ 2`），得新值 `v = m + pass`：

1. 若 `v ≤ M`（旧最大值）：新的最大值仍是 `M`，新的最小值不小于 `m`，故 `R' = M − m' ≤ M − m = R ≤ BigStride/2`。
2. 若 `v > M`：新的最大值是 `v = m + pass`，新的最小值不小于 `m`，故 `R' = m + pass − m' ≤ pass ≤ BigStride/2`。

因此两步都保持 `R ≤ BigStride/2`。这条不变式正是下一个问题的前提：只要极差不超过量程的一半，环绕差值的有符号解释就不会歧义。

### 7.3 补全 `Stride::partial_cmp`

思路：两个 8 位值如果真实差距在 ±127 以内，就能用「无符号差值当有符号看」来判断大小。

```rust
impl PartialOrd for Stride {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        let diff = self.0.wrapping_sub(other.0) as i8;
        Some(if diff < 0 { Ordering::Less } else { Ordering::Greater })
    }
}
```

验证提示里的两个例子：

- `125 < 255`：`125u8.wrapping_sub(255) = 126`，转 `i8` 得 `+126 > 0`，判为 Greater → `false` ✓
- `129 < 255`：`129u8.wrapping_sub(255) = 130`，转 `i8` 得 `-126 < 0`，判为 Less → `true` ✓

（因为题目假设两个 stride 永不相等，`diff == 0` 的分支不必处理；若要处理可返回 `Ordering::Equal`。）

> 本实验实现里 `stride` 是 `usize`、`BIG_STRIDE = 1 << 32`，测试规模内不会溢出，所以调度器直接用 `<` 比较；上面的比较器答案是针对 `u8` 受限存储的通用做法。

---

## 8. 荣誉准则

1. 在完成本次实验的过程（含此前学习的过程）中，我曾分别与 **以下各位** 就（与本次实验相关的）以下方面做过交流，还在代码中对应的位置以注释形式记录了具体的交流对象及内容：

   *workbuddy*

2. 此外，我也参考了 **以下资料**，还在代码中对应的位置以注释形式记录了具体的参考来源及内容：

   *(https://rcore-os.cn/rCore-Tutorial-Book-v3/)*

3. 我独立完成了本次实验除以上方面之外的所有工作，包括代码与文档。

   我清楚地知道，从以上方面获得的信息在一定程度上降低了实验难度，可能会影响起评分。

4. 我从未使用过他人的代码，不管是原封不动地复制，还是经过了某些等价转换。

   我未曾也不会向他人（含此后各届同学）复制或公开我的实验代码，我有义务妥善保管好它们。

   我提交至本实验的评测系统的代码，均无意于破坏或妨碍任何计算机系统的正常运转。

   我清楚地知道，以上情况均为本课程纪律所禁止，若违反，对应的实验成绩将按“-100”分计。

---

## 9. 对本次实验的反馈（选填）

本章是本阶段第一次要求改动调度器。前两章的改动集中在系统调用与内存管理，进程的调度结构基本没碰；本章要在 `manager.rs` 的 FIFO 队列上实现 stride 选择，同时还要为 spawn、fork、new 三处构造函数保持 stride 字段一致，改动面比前两章分散。建议指导书里明确列出「加调度字段时哪几处构造点必须同步修改」的清单，比较省时间。
