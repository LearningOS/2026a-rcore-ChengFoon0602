# 实验一：多道程序与分时多任务（ch3）

> 报告落在仓库 `reports/lab1.md`，`ch3` 分支只需这一份。
> 下面所有代码片段请与你 `os/src/` 里的实际代码核对一遍再交，以你的文件为准。

---

## 1. 实验内容

在 `ch3` 的框架上引入系统调用 `sys_trace`（syscall ID 410），用于追踪当前任务的系统调用历史，并在当前任务的内存空间中读写一个字节。接口定义：

```rust
fn sys_trace(trace_request: usize, id: usize, data: usize) -> isize
```

调用规范：

| `trace_request` | `id` 的含义 | 行为 | 返回值 |
|---|---|---|---|
| 0 | `*const u8` | 读取当前任务该地址处的一个字节，忽略 `data` | 该字节的值 |
| 1 | `*mut u8` | 把 `data` 的最低字节写入该地址 | 0 |
| 2 | 系统调用编号 | 返回当前任务调用该编号系统调用的次数，**本次调用也计入统计** | 调用次数 |
| 其他 | — | 忽略其余参数 | −1 |

本章尚未实现地址空间，用户程序的虚拟地址即物理地址，内核可以直接解引用访问，因此不实现地址合法性检查，只需要通过测试用例。

---

## 2. 实验环境

| 项 | 版本 |
|---|---|
| 运行环境 | Docker 镜像 `ubuntu:24.04` |
| QEMU | 8.2.2（`qemu-system-riscv64` / `qemu-riscv64`） |
| Rust 工具链 | `nightly-2024-05-02` |
| 目标平台 | `riscv64gc-unknown-none-elf` |
| 固件 | 仓库自带 RustSBI 0.4.1（`bootloader/rustsbi-qemu.bin`） |

---

## 3. 设计

### 3.1 计数器存放位置

需要为每个任务记录「每个系统调用被调用了多少次」。可选的存放位置有两个：

| 方案 | 分析 | 结论 |
|---|---|---|
| 放进 `TaskControlBlock` | 本版本的 `TaskControlBlock` 定义了 `#[derive(Copy, Clone)]`，并被存放在 `[TaskControlBlock; MAX_APP_NUM]` 的定长数组中。新增一个数百字节的计数字段会破坏 `Copy` 语义，同时让数组字面量初始化产生大量复制 | 不采用 |
| 放进 `TaskManagerInner` | 用二维数组按任务编号索引，任务切换时 `current_task` 变化，计数的归属自动跟随，不需要任何额外维护 | **采用** |

最终选择在 `TaskManagerInner` 中增加：

```rust
pub struct TaskManagerInner {
    tasks: [TaskControlBlock; MAX_APP_NUM],
    current_task: usize,
    /// 每个任务对每个系统调用的调用次数
    syscall_cnt: [[u32; MAX_SYSCALL_NUM]; MAX_APP_NUM],
}
```

`MAX_SYSCALL_NUM` 取 512，大于 `sys_trace` 自身的编号 410，保证任何合法系统调用编号都能落在这个表内。

### 3.2 计数时机

题目要求 `trace_request = 2` 查询时，**本次调用也计入统计**。这决定了计数不能写在 `sys_trace` 函数内部，否则查询 410 自身的调用次数时会少计一次。

因此把计数放在系统调用的统一入口 `syscall()` 中，在进入 `match` 分发之前完成：

```rust
pub fn syscall(syscall_id: usize, args: [usize; 3]) -> isize {
    crate::task::inc_syscall_count(syscall_id);
    match syscall_id {
        // ...
    }
}
```

这样无论最终分发到哪个 `sys_*` 函数，本次调用都已经先被记录，语义自然满足要求。

### 3.3 计数的读写接口

在 `os/src/task/mod.rs` 中提供两个模块级函数，封装对 `TASK_MANAGER` 内部表的访问：

```rust
pub fn inc_syscall_count(syscall_id: usize) {
    if syscall_id >= MAX_SYSCALL_NUM {
        return;
    }
    let mut inner = TASK_MANAGER.inner.exclusive_access();
    let cur = inner.current_task;
    inner.syscall_cnt[cur][syscall_id] += 1;
}

pub fn get_syscall_count(syscall_id: usize) -> isize {
    if syscall_id >= MAX_SYSCALL_NUM {
        return 0;
    }
    let inner = TASK_MANAGER.inner.exclusive_access();
    let cur = inner.current_task;
    inner.syscall_cnt[cur][syscall_id] as isize
}
```

这里不存在重入风险：陷入内核时硬件已经清除 `sstatus.SIE`，整个 trap 处理过程不响应时钟中断，不会出现「正在计数时被切换任务」的情况。

---

## 4. 关键实现

### 4.1 `sys_trace`

```rust
pub fn sys_trace(trace_request: usize, id: usize, data: usize) -> isize {
    match trace_request {
        0 => unsafe { *(id as *const u8) as isize },
        1 => {
            unsafe {
                *(id as *mut u8) = data as u8;
            }
            0
        }
        2 => get_syscall_count(id),
        _ => -1,
    }
}
```

三种请求的实现要点：

- `trace_request = 0`：把 `id` 直接当作指向 `u8` 的常量指针解引用。由于内核与用户程序共用同一套地址，不需要做页表转换。
- `trace_request = 1`：把 `data` 截断为 `u8`（`data as u8` 只保留最低一个字节），写入 `id` 指向的位置，返回 0。
- `trace_request = 2`：直接查询计数表，`syscall()` 入口的计数保证了查询结果包含本次调用。
- 其余取值一律返回 −1。

### 4.2 配置常量

```rust
/// 系统调用计数表容量
pub const MAX_SYSCALL_NUM: usize = 512;
```

---

## 5. 测试结果

使用官方检查器在本地评测：

```
make -C ci-user test CHAPTER=3
```

关键输出：

```
[PASS] found <get_time OK...!>
[PASS] found <Test sleep OK...!>
[PASS] found <current time_msec = (\d+)>
[PASS] found <time_msec = ... after sleeping ... ticks, delta = ...ms!>
[PASS] found <Test sleep1 passed...!>
[PASS] found <string from task trace test>
[PASS] found <Test trace OK...!>
Test passed: 7/7
```

全部 7 项检查通过，其中 `Test trace OK!` 对应本章作业要求。

直接运行内核也能观察到完整行为：

```
Test power_3 OK!
Test power_5 OK!
Test power_7 OK!
time_msec = 164 after sleeping 100 ticks, delta = 100ms!
Test sleep1 passed!
string from task trace test
Test trace OK!
Test sleep OK!
```

`power_3`、`power_5`、`power_7` 三个计算任务的输出相互交错，说明时钟中断能够正确抢占并轮转任务，分时多任务机制工作正常。开头的 `PageFault` 与 `IllegalInstruction` 来自 `ch2b_bad_*` 三个测例，这些测例的作用就是故意触发异常以验证内核的异常处理路径，属于预期输出。

---

## 6. 遇到的问题

**问题一：初始化代码误写入结构体定义，导致编译失败。**

错误信息为 `expected type, found keyword unsafe`，指向 `pub struct TaskManager` 的字段位置。原因是把 `lazy_static!` 内部构造 `TaskManager` 的初始化表达式（`inner: unsafe { UPSafeCell::new(...) }`）写进了结构体字段定义处，而字段位置只能写类型。

修正方法是把字段恢复为 `inner: UPSafeCell<TaskManagerInner>,`，`unsafe` 只包裹 `UPSafeCell::new(...)` 这一个表达式，并且只出现在 `lazy_static!` 的初始化块中。该解析错误同时引发了多个 `no field 'inner'` 的连带报错，修正后一并消失。

**问题二：检查器构建时无法访问 crates.io。**

`ci-user/user` 是新克隆的仓库，没有 `Cargo.lock`，因此 cargo 需要重新解析依赖索引，访问 `index.crates.io` 时持续出现 `SSL connect error` 并超时重试。由于 `build.py` 会为每个应用程序单独调用一次 `cargo build`，网络失败被逐次放大，表现为长时间卡住。

解决办法是先设置 `CARGO_NET_OFFLINE=true` 利用本地已有的 registry 缓存完成构建。若缓存缺失，则改用 `sparse+https://rsproxy.cn/index/` 作为 crates.io 的镜像源。

---

## 7. 小结

本次实验的核心是实现一个带状态的系统调用。技术上只用了最基础的内核数据结构访问与裸指针读写，但其中两处设计需要权衡：

1. **计数字段放在哪**，取决于目标结构的语义。`TaskControlBlock` 在本章是不可变、按值复制的小结构，适合放调度状态；而「每个任务的累计统计」本质属于全局调度器管理的信息，放进 `TaskManagerInner` 既符合职责划分，也避免了破坏 `Copy` 语义。
2. **计数时机早于分发**，是满足「本次调用也计入」这一细节要求的唯一自然实现。这一条如果遗漏，测试中查询 410 的返回值和预期会差 1，且现象隐蔽，不容易一眼看出。

另外，本章的系统调用直接解引用用户地址而不做检查，是因为地址空间隔离要到下一章才引入。这既是简化，也说明了隔离机制存在的意义。
