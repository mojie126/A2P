# 入参形态：cc-rs 会传 --target=<三元组>（或拆开的形态），rustc 链接器不传 target
$in = $args
# 丢弃 zig 不接受的 tune 参数（-mtune=generic 整体或 -mtune generic 拆开两种形态）
$filtered = @()
$skipNext = $false
foreach ($a in $in) {
  if ($skipNext) { $skipNext = $false; continue }
  if ($a -eq '-mtune=generic' -or $a -eq '-mtune') { if ($a -eq '-mtune') { $skipNext = $true }; continue }
  $filtered += $a
}
$out = @()
foreach ($a in $filtered) {
  switch ($a) {
    '--target=x86_64-unknown-linux-gnu' { $out += '-target'; $out += 'x86_64-linux-gnu' }
    '-target=x86_64-unknown-linux-gnu'  { $out += '-target'; $out += 'x86_64-linux-gnu' }
    'x86_64-unknown-linux-gnu'          { $out += 'x86_64-linux-gnu' }
    '-march=x86-64'                     { $out += '-march=x86_64' }
    default { $out += $a }
  }
}
# cc-rs 走预处理器探测时可能不传 target，补上
if (-not ($out -contains '-target')) { $out = @('-target','x86_64-linux-gnu') + $out }
& 'C:\Users\mojie126\AppData\Local\Temp\zig\zig-x86_64-windows-0.14.1\zig.exe' cc @out
exit $LASTEXITCODE
