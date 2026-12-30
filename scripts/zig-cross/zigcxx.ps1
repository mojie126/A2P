# C++ 依赖用（本仓库当前无 C++ 编译单元，留作 ring 之外依赖变化时的兜底）
$in = $args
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
if (-not ($out -contains '-target')) { $out = @('-target','x86_64-linux-gnu') + $out }
& 'C:\Users\mojie126\AppData\Local\Temp\zig\zig-x86_64-windows-0.14.1\zig.exe' c++ @out
exit $LASTEXITCODE
