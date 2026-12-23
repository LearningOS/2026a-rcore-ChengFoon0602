# 实验二：地址空间（ch4）

> 报告落在仓库 `reports/lab2.md`，`ch4` 分支要求 `lab1.md` + `lab2.md` 两份。
> 代码片段请与你 `os/src/` 里的实际实现核对一遍再交。

---

## 1. 实验内容

本章引入 Sv39 分页机制后，内核与用户程序不再共享同一套地址，原先直接解引用用户指针的实现全部失效。本实验要完成两部分：

**一、重写两个系统调用，恢复其在虚存下的功能**

| 系统调用 | ID | 要求 |
|---|---|---|
| `sys_get_time` | 169 | 把 `TimeVal` 写入用户给定地址，可能跨页 |
| `sys_trace` | 410 | 读/写用户内存、查询 syscall 调用次数；读写前须校验地址对用户可见且权限足够 |

`sys_trace` 的三种请求：0 读一个字节，1 写一个字节，2 查询当前任务对某个 syscall 的调用次数（含本次）；其余返回 −1。与前章的差别在于：地址不可见或权限不足时返回 `isize` 的 −1，而不是触发内核异常。

**二、实现匿名映射 `mmap` / `munmap`**

```rust
fn sys_mmap(start: usize, len: usize, prot: usize) -> isize   // ID 222
fn sys_munmap(start: usize, len: usize) -> isize              // ID 215
```

`start` 需页对齐，`len` 按页向上取整，`prot` 的 bit0/1/2 分别为读/写/执行且其余位必须为 0。成功返回 0，失败返回 −1。

---

## 2. 实验环境

| 项 | 版本 |
|---|---|
| 运行环境 | Docker 镜像 `ubuntu:24.04` |
| QEMU | 8.2.2 |
| Rust | `nightly-2024-05-02`，target `riscv64gc-unknown-none-elf` |
| 固件 | 仓库自带 RustSBI 0.4.1 |

---

## 3. 设计

### 3.1 虚存下如何访问用户内存

引入页表后，用户传入的地址是虚拟地址，且**可能跨页、可能未映射**。rCore 提供了 `translated_byte_buffer(token, ptr, len)`，它按页把一段用户地址切成若干物理内存切片。

但它内部对 `translate()` 直接 `unwrap()`，遇到未映射页会 panic，因此**不能用来做「地址是否合法」的判断**。正确顺序是：

1. 先用 `PageTable::from_token(token)` 构造一个页表视图，逐页 `translate(vpn)` 查 PTE；
2. 判断 `is_valid()`、`flags().contains(PTEFlags::U)`、以及读需要 `R` / 写需要 `W`；
3. 校验通过后再调用 `translated_byte_buffer` 做实际访问。

### 3.2 `sys_get_time`：处理跨页

`TimeVal` 是 16 字节，起始地址可能落在页尾，从而横跨两页。做法是把它按字节看待，逐片写入：

```rust
let src = unsafe {
    core::slice::from_raw_parts(
        &time_val as *const TimeVal as *const u8,
        core::mem::size_of::<TimeVal>(),
    )
};
let mut written = 0;
for dst in translated_byte_buffer(token, ts as *const u8, src.len()).iter_mut() {
    let n = dst.len().min(src.len() - written);
    dst[..n].copy_from_slice(&src[written..written + n]);
    written += n;
    if written == src.len() { break; }
}
```

每一片的长度不等（第一片可能从页中间开始），所以要用 `min` 计算本次能拷多少，不能假设一次拷完。

### 3.3 `sys_mmap`：校验 → 查重 → 建映射

```
参数校验：start 页对齐；prot & !0x7 == 0；prot & 0x7 != 0
区间查重：对 [start, start+len) 的每一页，若 PTE 有效则失败
权限转换：prot 的 bit0/1/2 → MapPermission::R/W/X，并补上 MapPermission::U
建映射：  MemorySet::insert_framed_area(start, start+len, perm)
```

两个要点：

- **`translate()` 返回 `Some` 不代表页有效**。`PageTable::find_pte` 走完三级索引后直接返回最后一级 PTE，不检查 V 位。所以判「已映射」必须 `pte.is_valid()`，只判 `is_some()` 会把空 PTE 当成已占用，导致合法的 mmap 被误拒。
- **`prot` 与 `MapPermission` 的位序不同**：prot 是 bit0=R、bit1=W、bit2=X；`MapPermission` 是 bit1=R、bit2=W、bit3=X。必须逐位转换，且一定要加 `U`，否则用户态访问会缺页。

### 3.4 `sys_munmap`：整段预检 + 逐页解除

```
参数校验：start 页对齐
区间预检：每一页都必须已映射，否则返回 -1（不做事后回滚）
解除映射：MemorySet::unmap_pages(start_vpn, end_vpn)
```

`unmap_pages` 的难点在于被解除的区间可能只覆盖某个 `MapArea` 的一部分，需要把原 area 拆成左、右两段。做法是按 vpn 用 `BTreeMap::split_off` 把 `data_frames` 切成三段：

```rust
let right_frames = area.data_frames.split_off(&cut_e);
let _dead = area.data_frames.split_off(&cut_s);   // 中段的 FrameTracker 在此析构，页框归还
```

随后逐页 `page_table.unmap(vpn)`，再按剩余范围重建左段与右段 `MapArea`。被丢弃的中段不需要显式回收——`FrameTracker` 的 `Drop` 会把页框还给帧分配器。

### 3.5 syscall 计数器

`sys_trace` 的第三种请求需要「当前任务调用某系统调用的次数」。沿用前一章的设计：在 `TaskManagerInner` 中按任务维护一张计数表，计数动作放在 `syscall()` 分发之前，保证查询 410 自身时「本次调用」已被计入。

与前章的差异是：ch4 的任务表从定长数组改成了 `Vec<TaskControlBlock>`（任务数从 16 变为 21），因此计数表也必须用 `Vec`，否则会越界。

---

## 4. 关键实现

### 4.1 用户地址校验

```rust
fn user_page_accessible(token: usize, addr: usize, need_write: bool) -> bool {
    let page_table = PageTable::from_token(token);
    match page_table.translate(VirtAddr::from(addr).floor()) {
        Some(pte) => {
            let f = pte.flags();
            pte.is_valid()
                && f.contains(PTEFlags::U)
                && if need_write { f.contains(PTEFlags::W) } else { f.contains(PTEFlags::R) }
        }
        None => false,
    }
}
```

### 4.2 `sys_trace`

```rust
pub fn sys_trace(trace_request: usize, id: usize, data: usize) -> isize {
    let token = current_user_token();
    match trace_request {
        0 => {
            if !user_page_accessible(token, id, false) { return -1; }
            match translated_byte_buffer(token, id as *const u8, 1).first() {
                Some(slice) if !slice.is_empty() => slice[0] as isize,
                _ => -1,
            }
        }
        1 => {
            if !user_page_accessible(token, id, true) { return -1; }
            match translated_byte_buffer(token, id as *const u8, 1).first_mut() {
                Some(slice) if !slice.is_empty() => { slice[0] = data as u8; 0 }
                _ => -1,
            }
        }
        2 => get_syscall_count(id),
        _ => -1,
    }
}
```

### 4.3 `mmap` / `munmap`

```rust
pub fn mmap(&self, start: usize, len: usize, prot: usize) -> isize {
    if start % PAGE_SIZE != 0 || prot & !0x7 != 0 || prot & 0x7 == 0 {
        return -1;
    }
    let mut inner = self.inner.exclusive_access();
    let cur = inner.current_task;
    let task = &mut inner.tasks[cur];

    let start_vpn = start / PAGE_SIZE;
    let end_vpn = (start + len + PAGE_SIZE - 1) / PAGE_SIZE;

    for i in start_vpn..end_vpn {
        if let Some(pte) = task.memory_set.translate(VirtPageNum(i)) {
            if pte.is_valid() { return -1; }
        }
    }

    if end_vpn > start_vpn {
        let mut perm = MapPermission::U;
        if prot & 0b001 != 0 { perm |= MapPermission::R; }
        if prot & 0b010 != 0 { perm |= MapPermission::W; }
        if prot & 0b100 != 0 { perm |= MapPermission::X; }
        task.memory_set.insert_framed_area(
            VirtAddr::from(start), VirtAddr::from(start + len), perm);
    }
    0
}
```

`munmap` 结构相同：先校验对齐，再逐页确认 `is_valid()`，全部通过后调用 `unmap_pages`。

---

## 5. 测试结果

本地评测：

```
make -C ci-user test CHAPTER=4

[PASS] found <get_time OK...!>
[PASS] found <Test sleep OK...!>
[PASS] found <current time_msec = (\d+)>
[PASS] found <time_msec = ... delta = ...ms!>
[PASS] found <Test sleep1 passed...!>
[PASS] found <string from task trace test>
[PASS] found <Test trace OK...!>
[PASS] found <Test 04_1 OK...!>
[PASS] found <Test 04_4 test OK...!>
[PASS] found <Test 04_5 ummap OK...!>
[PASS] found <Test 04_6 ummap2 OK...!>
[PASS] found <Test trace_1 OK...!>
[PASS] not found <FAIL: T.T>
[PASS] not found <Test sbrk failed!>
[PASS] not found <Should cause error, Test 04_2 fail!>
[PASS] not found <Should cause error, Test 04_3 fail!>

Test passed: 16/16
```

其中两条「not found」是负向测例：`ch4_mmap1` 写只读页、`ch4_mmap2` 读只写页，理想结果是被内核杀死且不输出提示。运行日志中对应的两条

```
[kernel] PageFault in application, bad addr = 0x10000000
```

即它们按预期触发了缺页。

---

## 6. 遇到的问题

**一、`prot` 与 `MapPermission` 位序不同。** 最初想直接用 `MapPermission::from_bits(prot)`，但 prot 的 bit0 是读，而 `MapPermission` 的 bit1 才是读，直接套会把「只读」映射成「无权限」。改为逐位转换后正常。

**二、判「已映射」不能只判 `Option::is_some()`。** `PageTable::find_pte` 在最后一级直接返回 PTE 而不检查 V 位，空 PTE 也会返回 `Some`。必须显式判断 `is_valid()`，否则已预留但未映射的地址会被误判为冲突。

**三、`translated_byte_buffer` 会 panic。** 它内部对 `translate()` 取 `unwrap()`，传入未映射地址会直接让内核崩溃，而不是返回错误。因此权限校验必须在调用它之前完成。

---

## 7. 问答题

### 7.1 SV39 页表项的组成与各标志位作用

Sv39 的页表项为 64 位，字段分布如下：

| 位 | 名称 | 作用 |
|---|---|---|
| 53–10 | PPN | 物理页号（44 位），下一级页表或最终物理页的基址 |
| 9–8 | RSW | 留给软件使用 |
| 7 | D (Dirty) | 该页是否被写过 |
| 6 | A (Accessed) | 该页是否被访问过 |
| 5 | G (Global) | 全局映射，切换 satp 时对应 TLB 项不失效 |
| 4 | U (User) | 为 1 表示 U 态可访问；为 0 则仅 S 态可访问 |
| 3 | X (eXecutable) | 可执行 |
| 2 | W (Writable) | 可写 |
| 1 | R (Readable) | 可读 |
| 0 | V (Valid) | 该页表项是否有效 |

几点说明：

- **R=0 且 W=1 是非法组合**，硬件视为无效。因此「只写」页无法表达，写权限必须与读权限同时存在。
- **U 位决定特权级隔离**：内核页的 U 为 0，用户态访问会触发缺页；用户页必须置 U。
- **A/D 位由硬件在访问时置位**，可用于实现页面置换算法；rCore 未使用。

### 7.2 缺页

**哪些异常可能是缺页导致的？** 三类：

| 异常 | scause | 触发场景 |
|---|---|---|
| Instruction Page Fault | 12 | 取指所在页无效或不可执行 |
| Load Page Fault | 13 | 读操作所在页无效或不可读 |
| Store/AMO Page Fault | 15 | 写操作所在页无效或不可写 |

**相关寄存器：**

| 寄存器 | 含义 |
|---|---|
| `scause` | 异常类型，用于区分上述三种缺页 |
| `stval` | 触发异常的虚拟地址 |
| `sepc` | 出错指令的地址；处理完缺页后需要重新执行该指令 |
| `sstatus.SPP` | 陷入前的特权级（U 或 S），决定返回目标 |
| `satp` | 当前页表根，缺页处理要在这张表上做 |

**Lazy 策略的好处：**

- 进程创建时不必为整个可执行文件分配物理页，只登记「这段地址对应磁盘上的哪个位置」；
- 启动快，且未被执行到的代码段完全不占内存；
- 物理内存的实际占用与程序真实访问量成正比，而不是与文件大小成正比。

**10 GiB 连续内存的页表内存估算：**

10 GiB ÷ 4 KiB = 2.5M 个页，每个页需要一个叶子 PTE（8 字节），合计约 20 MB；叶子页表共 2.5M / 512 ≈ 4900 张，再上一级约 10 张、根表 1 张，额外约 40 KB。**总量级为 10^7 字节（约 20 MB）**，全部在 mmap 时立即分配是明显浪费的——这正是 Lazy 策略的价值。

**swap 的页表表现：** 被换出的页其 PTE 的 V 位置 0（或 RSW 位标记），使访问时触发缺页；内核在缺页处理中从磁盘读回数据、重新建立映射，再返回用户态重执行那条指令。

### 7.3 单页表与双页表

**单页表下如何更换页表？** 在进程切换时，把 `satp` 写为新进程页表根页号的 token，并执行 `sfence.vma` 使旧 TLB 项失效。

**单页表下如何阻止用户态访问内核页？** 内核页的 PTE 不置 U 位（U=0）。U 态访问 U=0 的页会触发缺页，而 S 态不受此限制，从而在「共用一张页表」的前提下实现特权级隔离。

**单页表的优势：** 陷入内核时不需要切换 `satp`，也不需要刷新 TLB，syscall 与中断的进入/退出开销明显更低；内核可以直接用用户指针访问用户内存，省去地址翻译的额外步骤。

**双页表下何时更换页表？** 在 trap 处理路径的两端：`__alltraps` 进入内核时把 `satp` 切换为内核页表，`__restore` 返回用户态前切回用户页表。由于两套页表在 `TRAMPOLINE` 处映射了同一段代码，切换动作可以在跳板代码中完成而不中断执行流。

若由我设计一个单页表 OS，会选择**只在进程切换时更换 `satp`**，trap 进入/退出时保持页表不变，以换取更低的系统调用开销。

---

## 8. 荣誉准则

1. 在完成本次实验的过程（含此前学习的过程）中，我曾分别与 **以下各位** 就（与本次实验相关的）以下方面做过交流，还在代码中对应的位置以注释形式记录了具体的交流对象及内容：

   *work Buddy*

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

本章的工作量明显大于前一章：四个函数里 `sys_get_time` 与 `sys_trace` 是「迁移」（把前章实现搬到虚存语义下），`mmap` / `munmap` 是「新增」，而后者需要理解 `MapArea` 与页表的两层结构。`munmap` 涉及 `MapArea` 的拆分，是本章唯一需要改动内存管理模块内部数据结构的地方，建议在指导书中补充一段「为什么 `shrink_to` / `append_to` 不够用」的说明。
