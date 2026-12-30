# rustc 调链接器时不传 target，这里补上；zig cc 驱动会驱动链接
$args2 = @('-target','x86_64-linux-gnu') + $args
& 'C:\Users\mojie126\AppData\Local\Temp\zig\zig-x86_64-windows-0.14.1\zig.exe' cc @args2
exit $LASTEXITCODE
