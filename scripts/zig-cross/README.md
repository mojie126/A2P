# Windows 上用 zig 交叉构建 Linux 插件包的包装脚本

原理与要求见仓库根 README.md 的「Cross-compiling Linux」一节：zig 提供 C/C++ 编译器与链接器，包装层负责三元组重写与参数适配（zig 不接受 `-mtune=generic`，`-march=x86-64` 要写成 `-march=x86_64`，rustc 调链接器不传 target 须补上）。

脚本假定 zig 解压在 `%TEMP%\zig\zig-x86_64-windows-0.14.1\`（当前实测位置），其它位置时改各 ps1 文件末尾的 zig.exe 路径。

## 用法（bash 示例）

```bash
ZCROSS="<本仓库>/scripts/zig-cross"
export CXX_x86_64_unknown_linux_gnu="$ZCROSS/zigcxx.cmd"
export AR_x86_64_unknown_linux_gnu="$ZCROSS/zigar.cmd"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$ZCROSS/zigld.cmd"
cargo build --release -p agent2api-providers --target x86_64-unknown-linux-gnu
node scripts/pack.mjs --target x86_64-unknown-linux-gnu --skip-build
```

cmd 包装层只做转发（`pwsh -NoProfile -File`），实际参数处理在各 ps1；`zigcc.ps1` 同时处理 cc-rs 探测阶段不传 target 与 `-mtune=generic` 被拆成 `-mtune generic` 两种形态。
