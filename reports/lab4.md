# 实验四：文件系统 easy-fs 与进程间通信（ch6，含 ch7 问答题）

> 分支：`ch6`。本报告覆盖 ch6 的编程作业（`linkat` / `unlinkat` / `fstat`）与上一章代码迁移，并按要求一并回答 ch7 的两道问答题。

## 1. 实验内容

本章新增三个系统调用，并需要扩展 `easy-fs` 以支持硬链接：

| 系统调用 | ID | 签名 | 功能 |
|---|---:|---|---|
| `sys_linkat` | 37 | `(old_name: *const u8, new_name: *const u8) -> isize` | 为已有文件创建一个新名字的硬链接；同名或原文件不存在返回 -1 |
| `sys_unlinkat` | 35 | `(name: *const u8) -> isize` | 删除一个目录项（取消链接）；不存在返回 -1；链接数归零时回收 inode 与数据块 |
| `sys_fstat` | 80 | `(fd: usize, st: *mut Stat) -> isize` | 由 fd 查文件元数据写入用户 `Stat`：`dev=0`、`ino`、`mode`、`nlink` |

同时，ch6 模板把前两章的功能重新置空，因此本章先迁移恢复 `sys_get_time`、`sys_mmap`、`sys_munmap`、`sys_spawn`、`sys_set_priority` 与 stride 调度，再实现上述三个新调用，并保证前章全部测例通过。

**200 字总结**：在 `DiskInode` 中增加 `nlink` 并把直接索引数由 28 改为 27，使结构体仍为 128 字节；在 `easy-fs` 的 `Inode` 上实现 `link` / `unlink` / `ino` / `nlink` / `is_dir`，`unlink` 用末尾目录项覆盖被删项并 `size -= DIRENT_SZ`，`nlink` 归零时 `clear` 数据块并 `dealloc_inode` 归还 inode 位图；在 `EasyFileSystem` 增加 `get_inode_id` 与 `dealloc_inode`。内核侧给 `File` trait 增加带默认实现的 `fstat`，由 `OSInode` 覆盖返回 `Stat`，并在 `syscall/fs.rs` 实现 `sys_fstat`、`sys_linkat`、`sys_unlinkat`，`fs/mod.rs` 导出 `ROOT_INODE`。

## 2. 实验环境

- 运行方式：Docker 镜像 `rcore-docker-qemu8`（QEMU 8.2.2，与评测一致）
- Rust：`nightly-2024-05-02`，target `riscv64gc-unknown-none-elf`
- 仓库分支：`ch6`；`easy-fs` 为 `os/Cargo.toml` 的路径依赖（`path = "../easy-fs"`），`easy-fs-fuse` 使用同一份 crate
- 镜像生成：`os/Makefile` 的 `fs-img` 每次先删 `fs.img` 再运行 `easy-fs-fuse`，因此修改 `DiskInode` 布局后打包端自动按新布局生成磁盘镜像

## 3. 设计

### 3.1 硬链接数存哪里：`DiskInode.nlink` 与 128 字节约束

硬链接数必须能被 `link` 快速增加、被 `unlink` 快速减少、被 `fstat` 直接读出，最自然的位置是 `DiskInode` 里加一个 `nlink: u32` 字段。但 `DiskInode` 原本恰好是 128 字节：

```
size(4) + direct[28](112) + indirect1(4) + indirect2(4) + type_(4) = 128
```

而 `EasyFileSystem::create` 是用**字节数**估算 inode 区域块数的：

```rust
let inode_area_blocks = ((inode_num * size_of::<DiskInode>() + BLOCK_SZ - 1) / BLOCK_SZ) as u32;
```

若直接加字段使结构体变为 132 字节：每块只能放 `512 / 132 = 3` 个 inode（余 116 字节浪费），但块数公式按 132 字节连续排布计算只有 1056 块，只放得下 3168 个 inode，而 inode 位图有 4096 位；分配靠后的 inode 时 `get_disk_inode_pos` 算出的块号会越过 inode 区域写进数据区，造成文件系统映像损坏。

**做法**：把 `INODE_DIRECT_COUNT` 从 28 减到 27，腾出的 4 字节放 `nlink`，结构体仍为 128 字节（512/128=4 整除），所有派生常量（`DIRECT_BOUND`、`INDIRECT1_BOUND`、`total_blocks` 等）都由 `INODE_DIRECT_COUNT` 自动推导，无需逐个改。代价是单个文件的最大直接索引少一个数据块（4 KiB），对本章测例与实际使用都足够；`fs.img` 每次构建重打，不存在旧镜像兼容问题。

`DiskInode::initialize` 中把 `nlink` 置为 1：无论是根目录（`EasyFileSystem::create` 中 `root_inode.initialize(Directory)`）还是新文件（`create` 中的 `initialize(File)`）都从 1 开始计数。

### 3.2 目录项：`link` 追加，`unlink` 不写全 0

目录项的读取依赖 `file_count = disk_inode.size / DIRENT_SZ`，目录项必须**连续稠密**。

- `link(name, inode)`：先确认目录内没有同名项；取 `inode.ino()` 作为目录项中的 inode 号；在末尾 `file_count * DIRENT_SZ` 处写一个 `DirEntry::new(name, inode_id)`，在此之前用 `self.increase_size((file_count+1)*32, ...)` 保证有新块可用（与现有 `create` 的写法一致）；最后把目标 inode 的 `nlink += 1` 并 `block_cache_sync_all()`。
- `unlink(name)`：先扫描目录找到名字对应的下标 `idx`；**不能把该项简单写 0**，否则 `size` 不变、`file_count` 仍把它算进去，后续 `find_inode_id` 会读到 `name()` 为空串的“幽灵目录项”，甚至导致遍历 panic。正确做法是把**最后一条**目录项复制到 `idx`，再把 `disk_inode.size -= DIRENT_SZ`，使有效项仍然连续。这里不回收目录自身可能空出来的数据块（目录很小，最多浪费一个块），逻辑更简单且不影响正确性。

### 3.3 链接数归零后的回收

`unlink` 找到目标 inode 后把 `nlink` 减 1：

- 若结果非 0，仅目录项消失、数据仍可通过其它硬链接访问；
- 若结果为 0，调用 `inode.clear()`：它会沿 `direct / indirect1 / indirect2` 清空全部数据块并通过 `easy_fs.dealloc_data` 归还数据位图；随后调用 `EasyFileSystem::dealloc_inode(inode_id)`（新增方法，内部 `inode_bitmap.dealloc(&self.block_device, inode_id)`）归还 inode 位图，并同步块缓存。

这样满足指导书“彻底删除文件时回收 inode 及数据块”的要求，也使 `ch6_file3` 的 10 轮 create/write/unlink 循环不会耗尽 inode 位图或数据块。简化之处：不实现 POSIX「文件仍被打开时延迟到最后一个 fd 关闭才回收」的语义（本章测试在最后一次 `unlink` 前已 `close(fd)`）。

### 3.4 `fstat`：避免对 `dyn File` 向下转型

`fd_table` 中的元素类型是 `Arc<dyn File + Send + Sync>`，而 `fstat` 需要访问 `OSInode` 内部的 `easy_fs::Inode`。`Any::downcast_ref` 需要先转成 `&dyn Any`，在 `nightly-2024-05-02` 上 trait upcasting 尚未稳定，做起来别扭；因此给 `File` trait 增加一个**带默认实现**的方法：

```rust
fn fstat(&self) -> Option<Stat> { None }
```

`OSInode` 覆盖它，用 `inode.is_dir()` / `inode.nlink()` / `inode.ino()` 组装 `Stat`；`Stdin`、`Stdout` 走默认实现返回 `None`，`sys_fstat` 对它们返回 -1。`Stat` 定义在 `fs/mod.rs`，其 `pad` 字段在子模块 `fs::inode` 中可见，因此可直接构造。

`ino` 的求法：`Inode` 只保存 `(block_id, block_offset)`，不保存 inode 编号。在 `EasyFileSystem` 中加逆运算：

```rust
let inode_size = size_of::<DiskInode>();
let inodes_per_block = BLOCK_SZ / inode_size;
inode_id = (block_id - inode_area_start_block) * inodes_per_block + block_offset / inode_size
```

同一 inode 无论通过多少个硬链接名字打开，`(block_id, block_offset)` 相同，因此 `fstat` 的 `ino` 相等，满足 `ch6_file2` 对 `stat2.ino == stat.ino` 的断言。

### 3.5 前章代码迁移与 ch6 的差异点

ch6 模板不是 ch5 的延续，需要手工迁移（cherry-pick 会因结构体差异大量冲突）：

| 文件 | 迁移内容 |
|---|---|
| `os/src/config.rs` | 加 `BIG_STRIDE = 1 << 32` |
| `os/src/mm/memory_set.rs` | 补回 `unmap_pages`（`split_off` 拆 `MapArea`，中段 `FrameTracker` 析构归还物理页） |
| `os/src/task/manager.rs` | `fetch` 改为遍历就绪队列选最小 `stride` 者，取走后 `stride += pass` |
| `os/src/task/task.rs` | `TaskControlBlockInner` 加 `stride / priority / pass`；`new`、`fork`、`spawn` 三处初始化；加 `mmap` / `munmap` / `set_priority` |
| `os/src/syscall/process.rs` | 恢复 `sys_get_time`（`translated_byte_buffer` 跨页写）、`sys_mmap`、`sys_munmap`、`sys_spawn`、`sys_set_priority` |

两个与 ch5 不同的地方值得注意：

1. **TCB 新增了 `fd_table`**。ch6 的 `TaskControlBlockInner` 多了文件描述符表，因此新写的 `spawn` 在构造子进程时必须初始化为 `[Stdin, Stdout, Stdout]`，不能用 ch5 的版本原样照抄。
2. **`sys_spawn` 取 ELF 的方式变了**。ch6 的 `sys_exec` 已从 `get_app_data_by_name` 改成 `open_file(path, OpenFlags::RDONLY)` + `read_all()`；ch6 的 `loader` 也不再提供按名取应用数据的接口。所以 `sys_spawn` 改为读文件系统中的 ELF 数据再 `task.spawn(&all_data)`，这与「所有程序都在 easy-fs 里」的本章模型一致。

`os/src/syscall/mod.rs` 的分发在模板中已全部就位，无需改动。

### 3.6 锁与借用

- `Inode::ino()` 内部会 `self.fs.lock()`；在 `link` 中必须先算出 `inode_id`，再 `let mut fs = self.fs.lock()`，否则同一把 `spin::Mutex` 重入会自旋死锁。
- 在 `unlink` 中 `inode.clear()` 内部也会锁 fs，因此在构造 `inode`、拿到位置后不能持有 fs guard 再调用 clear；代码中把 `get_disk_inode_pos` 放在局部作用域里让 guard 提前释放。
- `sys_fstat` 先把 `Arc<dyn File>` `clone` 出来并 `drop(inner)`，再调用 `file.fstat()` 与 `translated_refmut`，避免一直持有当前 TCB 的 `UPSafeCell` 独占借用。

## 4. 关键实现

### 4.1 `easy-fs/src/layout.rs`

```rust
const INODE_DIRECT_COUNT: usize = 27;

#[repr(C)]
pub struct DiskInode {
    pub size: u32,
    pub direct: [u32; INODE_DIRECT_COUNT],
    pub indirect1: u32,
    pub indirect2: u32,
    type_: DiskInodeType,
    /// number of hard links
    pub nlink: u32,
}

impl DiskInode {
    pub fn initialize(&mut self, type_: DiskInodeType) {
        self.size = 0;
        self.direct.iter_mut().for_each(|v| *v = 0);
        self.indirect1 = 0;
        self.indirect2 = 0;
        self.type_ = type_;
        self.nlink = 1;
    }
}
```

### 4.2 `easy-fs/src/efs.rs`

```rust
pub fn get_inode_id(&self, block_id: u32, block_offset: usize) -> u32 {
    let inode_size = core::mem::size_of::<DiskInode>();
    let inodes_per_block = (BLOCK_SZ / inode_size) as u32;
    (block_id - self.inode_area_start_block) * inodes_per_block
        + (block_offset / inode_size) as u32
}

pub fn dealloc_inode(&mut self, inode_id: u32) {
    self.inode_bitmap.dealloc(&self.block_device, inode_id as usize);
}
```

### 4.3 `easy-fs/src/vfs.rs`（`impl Inode`）

```rust
pub fn ino(&self) -> u32 {
    let fs = self.fs.lock();
    fs.get_inode_id(self.block_id as u32, self.block_offset)
}

pub fn nlink(&self) -> u32 {
    self.read_disk_inode(|disk_inode| disk_inode.nlink)
}

pub fn is_dir(&self) -> bool {
    self.read_disk_inode(|disk_inode| disk_inode.is_dir())
}

pub fn link(&self, name: &str, inode: &Arc<Inode>) -> bool {
    let inode_id = inode.ino();
    if self
        .read_disk_inode(|disk_inode| self.find_inode_id(name, disk_inode))
        .is_some()
    {
        return false;
    }
    let mut fs = self.fs.lock();
    self.modify_disk_inode(|disk_inode| {
        assert!(disk_inode.is_dir());
        let file_count = (disk_inode.size as usize) / DIRENT_SZ;
        let new_size = (file_count + 1) * DIRENT_SZ;
        self.increase_size(new_size as u32, disk_inode, &mut fs);
        let dirent = DirEntry::new(name, inode_id);
        disk_inode.write_at(file_count * DIRENT_SZ, dirent.as_bytes(), &self.block_device);
    });
    inode.modify_disk_inode(|disk_inode| {
        disk_inode.nlink += 1;
    });
    block_cache_sync_all();
    true
}

pub fn unlink(&self, name: &str) -> bool {
    let inode_id = match self.read_disk_inode(|disk_inode| self.find_inode_id(name, disk_inode)) {
        Some(id) => id,
        None => return false,
    };
    // 用最后一条覆盖被删项，再缩短 size（不能写全 0）
    self.modify_disk_inode(|disk_inode| {
        assert!(disk_inode.is_dir());
        let file_count = (disk_inode.size as usize) / DIRENT_SZ;
        let mut idx = 0;
        for i in 0..file_count {
            let mut dirent = DirEntry::empty();
            assert_eq!(
                disk_inode.read_at(i * DIRENT_SZ, dirent.as_bytes_mut(), &self.block_device),
                DIRENT_SZ,
            );
            if dirent.name() == name {
                idx = i;
                break;
            }
        }
        let last = file_count - 1;
        if idx != last {
            let mut last_dirent = DirEntry::empty();
            disk_inode.read_at(last * DIRENT_SZ, last_dirent.as_bytes_mut(), &self.block_device);
            disk_inode.write_at(idx * DIRENT_SZ, last_dirent.as_bytes(), &self.block_device);
        }
        disk_inode.size -= DIRENT_SZ as u32;
    });

    let (block_id, block_offset) = {
        let fs = self.fs.lock();
        fs.get_disk_inode_pos(inode_id)
    };
    let inode = Arc::new(Self::new(
        block_id, block_offset, self.fs.clone(), self.block_device.clone(),
    ));
    let nlink = inode.modify_disk_inode(|disk_inode| {
        if disk_inode.nlink > 0 {
            disk_inode.nlink -= 1;
        }
        disk_inode.nlink
    });
    if nlink == 0 {
        inode.clear();
        let mut fs = self.fs.lock();
        fs.dealloc_inode(inode_id);
    }
    block_cache_sync_all();
    true
}
```

### 4.4 `os/src/fs/mod.rs` 与 `os/src/fs/inode.rs`

```rust
// fs/mod.rs：File trait 新增
/// Get the stat of the file (default: not supported)
fn fstat(&self) -> Option<Stat> {
    None
}

// 导出根 inode 供 syscall 层使用
pub use inode::{list_apps, open_file, OSInode, OpenFlags, ROOT_INODE};
```

```rust
// fs/inode.rs：impl File for OSInode
fn fstat(&self) -> Option<Stat> {
    let inner = self.inner.exclusive_access();
    let inode = &inner.inode;
    let mode = if inode.is_dir() {
        StatMode::DIR
    } else {
        StatMode::FILE
    };
    Some(Stat {
        dev: 0,
        ino: inode.ino() as u64,
        mode,
        nlink: inode.nlink(),
        pad: [0; 7],
    })
}
```

### 4.5 `os/src/syscall/fs.rs`

```rust
pub fn sys_fstat(fd: usize, st: *mut Stat) -> isize {
    let task = current_task().unwrap();
    let inner = task.inner_exclusive_access();
    if fd >= inner.fd_table.len() {
        return -1;
    }
    let file = match &inner.fd_table[fd] {
        Some(file) => file.clone(),
        None => return -1,
    };
    drop(inner);
    let token = current_user_token();
    match file.fstat() {
        Some(stat) => {
            *translated_refmut(token, st) = stat;
            0
        }
        None => -1,
    }
}

pub fn sys_linkat(old_name: *const u8, new_name: *const u8) -> isize {
    let token = current_user_token();
    let old_name = translated_str(token, old_name);
    let new_name = translated_str(token, new_name);
    if ROOT_INODE.find(&new_name).is_some() {
        return -1;
    }
    if let Some(inode) = ROOT_INODE.find(&old_name) {
        if ROOT_INODE.link(&new_name, &inode) {
            return 0;
        }
    }
    -1
}

pub fn sys_unlinkat(name: *const u8) -> isize {
    let token = current_user_token();
    let name = translated_str(token, name);
    if ROOT_INODE.find(&name).is_none() {
        return -1;
    }
    if ROOT_INODE.unlink(&name) { 0 } else { -1 }
}
```

> 说明：`sys_linkat` 的同名判断覆盖了「新旧名字一致」的情况（因为旧文件必然存在，`find(new)` 为 `Some` 直接返回 -1）；其它兼容性参数（`olddirfd`、`newdirfd`、`flags`）由 `syscall/mod.rs` 的分发忽略。

## 5. 测试结果

本地 checker（离线模式）：

```sh
export CARGO_NET_OFFLINE=true
make -C ci-user test CHAPTER=6
```

输出摘要：

```
Test passed4461846451: 31/31
make restore
make[1]: Entering directory '/mnt/ci-user'
Restoring original files from temp-* dirs
make[1]: Leaving directory '/mnt/ci-user'
Report for lab1 found.
Report for lab2 found.
Report for lab3 found.
Report for lab4 needed. Add your report to reports/lab4.pdf or reports/lab4.md
make: *** [Makefile:121: test] Error 1
```

`Error 1` 仅因为写这份报告前 `reports/lab4.md` 尚不存在；补齐后重跑应以退出码 0 结束并输出 `Report for lab4 found.`。

测试覆盖：

| 类别 | 测例 | 结果 |
|---|---|---|
| 本章新功能 | `ch6_file0`（create/write/read）、`ch6_file1`（fstat：`mode=FILE`、`nlink=1`）、`ch6_file2`（link/unlink：nlink 2→4→3→1、同 inode）、`ch6_file3`（10 轮 create/write/unlink，unlink 后 open 必须失败） | 全部通过 |
| 前章迁移 | ch2b 基础/异常、ch3 分时与 sleep、ch4 `sbrk`/`mmap`/`munmap`、ch5 `fork`/`wait`/`spawn`/`stride` | 全部通过 |
| 负向预期 | `ch2b_bad_*` 触发 PageFault / IllegalInstruction 被内核杀掉 | 符合预期，不是失败 |

其中 `ch6_file2` 的关键断言：`link` 后 `nlink == 2`、`link` 两次后 `nlink == 4`、`unlink(fname)` 后 `nlink == 3`、再 `unlink` 两次后 `nlink == 1`、以及打开不同硬链接名后 `stat2.ino == stat.ino`。`ch6_file3` 验证了 `unlink` 真正移除了目录项（解除链接后 `open` 返回负数），也间接验证了 inode 与数据块回收路径没有泄漏到影响后续创建。

注意：`ch6_usertest` 只汇总 `Usertests passed!` 且不检查子测例退出码，因此我不止看这一句，还逐个确认了四个 `ch6_file*` 各自打印的 `Test ... OK!` 以及 `ch6_usertest` 输出中 `Process <真实PID> exited with code 0`（PID 不是 -1，说明 `spawn` 真正启动并要求了子进程）。

## 6. 遇到的问题

1. **模板把 ch4/ch5 的成果重置**：`process.rs` 的五个函数再次变回 `NOT IMPLEMENTED`，`memory_set.rs` 没有 `unmap_pages`，`task.rs` 也没有 stride 字段与 `mmap`/`munmap`/`spawn`。并且 ch6 的 TCB 新增了 `fd_table`、`sys_exec` 改为读 easy-fs 中的文件，直接 cherry-pick ch5 会大面积冲突。处理方式是手工逐项迁移，`spawn` 补上 `fd_table: vec![Stdin, Stdout, Stdout]`，并把取 ELF 的方式改为 `open_file(path, RDONLY)` + `read_all()`。
2. **`DiskInode` 大小与 inode 区域块数公式不一致的陷阱**：加 `nlink` 会让结构体 128→132 字节，看似只多 4 字节，但 `EasyFileSystem::create` 按字节数估算块数，而实际每块只能放 `512/132=3` 个 inode，4096 个 inode 需要 1366 块却被只分配 1056 块，靠后的 inode 会被写到数据区。通过把 `INODE_DIRECT_COUNT` 28→27 腾出 4 字节，保持 128 字节整除，从根上避免。
3. **`#![deny(missing_docs)]` 与重复导出**：给 `fs/mod.rs` 追加而不是替换 `pub use inode::{...}` 产生 E0252 重复导入；加上 `ROOT_INODE` 后 `lazy_static!` 生成的公开静态项又触发 missing_docs。修正为只保留一条 `pub use inode::{..., ROOT_INODE};`，并在 `pub static ref ROOT_INODE` 上方补 `///` 文档注释。
4. **锁重入隐患**：`Inode::ino()` 内部会再锁一次 `fs` Mutex，若在已持有 `fs` guard 时调用会死锁；在 `link` 中先算 `ino` 再取锁，在 `unlink` 中把取位置放在局部作用域提前释放锁，并在 `inode.clear()` 前不持锁。

## 7. 问答题

### 7.1 ch6：easy-fs 中的 root inode 起什么作用？如果 root inode 中的内容损坏了，会发生什么？

**作用**：root inode（inode 编号 0）是整个文件系统的根目录，也是唯一的目录入口。`EasyFileSystem::create` 时第一个 `alloc_inode()` 就把它初始化为 `DiskInodeType::Directory`，之后：

- `root_inode(&efs)` 通过 `get_disk_inode_pos(0)` 得到它的 `(block_id, block_offset)`；
- 内核启动后 `ROOT_INODE`（`Arc<Inode>`）就是它；`list_apps()` 调用 `ROOT_INODE.ls()` 扫描它管理的目录项，列出所有应用名；
- `open_file`、`create`、`find`、`link`、`unlink` 都从它出发：`find` 在 root 目录数据块中按名字线性扫描 `DirEntry`（`size / 32` 条），`create` 在 root 目录末尾追加一条目录项并分配新 inode；
- Linux 里 `/` 的地位类似：所有文件的 inode 号都记录在 root 目录的数据块里（本章 easy-fs 是单层目录）。

**损坏的后果**（取决于损坏的是 `DiskInode` 的哪个字段）：

- `size` 字段异常：若变大，`ls/find` 会按 `file_count = size / 32` 多读数据块，读到无效/全零的 `DirEntry`，`DirEntry::name()` 在找 NUL 时可能越界 panic，或得到乱码名字；若变小，原文件全部“消失”，`find` 返回 `None`；若变成非 `DIRENT_SZ` 的倍数，则遍历边界错位，`find_inode_id` 失败。
- `direct[]` / `indirect1` 等数据块指针被破坏：`find_inode_id` 调 `DiskInode::read_at` 时会访问错误的数据块号，可能 `assert!(block_id < total_blocks)` 失败 panic，或读到垃圾数据把 `inode_id` 解析成超过 inode 总数的值，进一步在 `get_disk_inode_pos` / `get_block_cache` 处越界 panic。
- `type_` 不再是 `Directory`：`assert!(disk_inode.is_dir())` 直接失败。
- 根目录本身在 `usertests` 之前就被用来启动 `initproc` / `user_shell`（`spawn` / `exec` 都靠 `open_file(path)` 找程序），因此 root inode 坏掉会导致内核无法找到任何用户程序，系统在启动 shell 之前就 panic 或停在找不到程序的错误里，整个文件系统不可用。
- 若损坏来自磁盘内容且之后调用 `block_cache_sync_all()`，损坏会写回 `fs.img` 持久化；恢复办法是用 `easy-fs-fuse` 重新打包镜像（这也解释了 `fs-img` 每次构建先删后重建的做法）。

### 7.2 ch7：举出一个使用 pipe 的实际应用例子

最典型的是 shell 的管道命令：

```sh
cat file.txt | wc -l          # 统计文件行数
ps aux | grep qemu            # 过滤进程列表
find . -name '*.rs' | xargs grep TODO   # 把路径流喂给下一条命令
```

以 `cat file.txt | wc -l` 为例：shell 先调用 `pipe()`（或直接由系统调用 pipe(2) 创建内核中的环形缓冲区），再 `fork` 两个子进程：

- 左子进程把 `stdout` 重定向到管道写端，`exec("cat", "file.txt")` 把文件内容写进管道；
- 右子进程把 `stdin` 重定向到管道读端，`exec("wc", "-l")` 从管道读字节并统计换行；
- 父进程关闭写端后等待两个子进程结束。

两个进程通过内核中的 32 字节环形缓冲区（本章 easy-fs/rCore 的 `pipe` 实现就是 `RING_BUFFER_SIZE = 32`，基于 `Arc<Mutex<...>>` 共享缓冲区 + 读写端 `Weak` 引用计数）并发地“写满则阻塞、读空则阻塞”，数据不经过磁盘临时文件；`cat` 写完退出后关闭写端，`wc` 读到 EOF 结束。`Pipeline` 的经典用途是让多个短小、单功能的 Unix 工具通过 `|` 组合成完整的数据处理链，无需每个工具都内置各种选项。

其它例子：`dmesg | less` 分页查看内核日志、`git log --oneline | head -20`、`curl url | jq .` 等；本质都是「一个进程写、另一个进程读」的生产者—消费者模型。

### 7.3 ch7：多进程相互通信时，给每对进程建管道太繁琐，请设计一个更易用的多进程通信机制

可以把目标归纳为：**可命名寻址**（不靠继承来的匿名 fd）、**多对多**（不是一对一）、**全双工/有消息边界**、**同步与异步并用**、**生命周期明确**。一个可行的设计分两层：

**一、命名通道（Named Pipe / FIFO）**：把管道从“匿名文件描述符”升级为有路径名的特殊文件，例如 `/tmp/server.sock` 或 `/run/msg.sock`。任何进程只需 `open(path)` 就能在无亲缘关系时获得读端或写端，名字通过目录项与 inode 统一管理。它解决了一对一建管道的繁琐，但仍是一对一字节流，适合简单场景（比硬编码 fd 方便很多）。

**二、基于地址的套接字（Socket）**：为每个端点分配一个地址（AF_UNIX 路径名或抽象命名空间，跨主机则 IP + 端口）和一个内核维护的监听队列。接口设计：

- `socket(domain, type)` 创建端点；`bind(addr)` 绑定名字；`listen(backlog)` 进入监听态；
- `connect(addr)` 建立连接，`accept()` 在服务端取出一条连接得到一个**新的双向通道端点**（全双工字节流，可加消息边界模式 SOCK_SEQPACKET）；
- 端点内部同样由环形缓冲区实现，支持多路复用 `select/poll` 一次性等待多个通道变为可读/可写，避免轮询阻塞在单条通道上；
- `fork` 后子进程关闭写端可触发 EOF（与管道的 `Weak` 引用计数语义一致），`close` 后若引用计数归零则回收缓冲区；权限由文件系统权限/抽象命名空间的用户组控制。

若需要「一对多、解耦、发布订阅」，再在其上实现**消息中间件（broker）**：进程向一个共享的 broker 端点注册或订阅主题，broker 维护「主题 → 订阅者端点」路由表；发送者只需知道主题名，不关心有多少接收者，收件者可以异步取消息（提供持久化队列与优先级）。IPC 系统（如 D-Bus、ROS 的 topic、ZeroMQ）都属于这一层，它们用命名服务/服务发现屏蔽端点地址，支持多对多与进程生命周期变化。

我若只做课程实验的简化版，会选「**AF_UNIX 命名套接字 + `poll` 多路复用 + 引用计数回收**」这条路线：它比每对进程一个匿名 pipe 多出约「名字管理 + listen/accept 队列」，但换来无亲缘进程互通、全双工、多客户端接入与可等待多个通道的能力；实现上可复用现有 pipe 的 `Arc`/`Weak` 共享缓冲区与阻塞唤醒逻辑，把「一对读写端」扩展为「一个有监听队列的端点」，是最小改动下最通用的方案。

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

本章是第一次真正修改「文件系统数据结构」：`DiskInode` 加 `nlink` 看似只要改一个字段，但直接加会让结构体从 128 字节变成 132 字节，而 `EasyFileSystem::create` 的 `inode_area_blocks` 是按字节数估算块数的，会少算块数。这一点指导书没有提示，我是在算字节数时发现的；建议在指导书或实验提示里补一句「修改 `DiskInode` 字段前后要核对 `size_of::<DiskInode>()` 与 inode 区域块数的关系」，能省掉不少人踩坑的时间。

另外本章测例 `ch6_file2` 的注释说「最后一个 unlink 不回收 inode 与数据块也可以」，但 `ch6_file3` 连续 10 轮 create/unlink 实际上隐含着回收 capacity 的要求（至少 inode 位图数量有限），如果指导书能明确「推荐实现完整回收」会更清楚。三个系统调用合计的工作量适中，难度高于 ch4 略有挑战但可控。
