# Windows 挂载冒烟测试：需要已安装 WinFsp，并用 --features winfsp 构建过程序。
# 用法：pwsh -File tests/winfsp/smoke.ps1 <filestore.exe 的路径>
param([string]$Exe = "target\release\filestore.exe")
$ErrorActionPreference = 'Stop'
# 程序的输出是 UTF-8；不设的话按系统代码页解码，中文会乱。
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$work = Join-Path ([System.IO.Path]::GetTempPath()) ("fs-smoke-" + [guid]::NewGuid())
New-Item -ItemType Directory "$work\disk" | Out-Null
$db = "$work\fs.db"
# 本机配置（自动挂载的记录）也放在临时目录里，不碰这台机器上的。
$env:FILESTORE_CONFIG_DIR = "$work\config"
function Fs { & $Exe --db $db @args; if ($LASTEXITCODE -ne 0) { throw "filestore $args 失败" } }
function Check($cond, $msg) { if (-not $cond) { throw "失败：$msg" } else { Write-Host "ok: $msg" } }
function Annotate($text) { Write-Host ("::error::" + ($text -replace "`r?`n", " | ")) }
# 任何位置的失败都输出成注解，再以非零退出。
trap { Annotate ("失败：" + $_.Exception.Message + " @ 第 " + $_.InvocationInfo.ScriptLineNumber + " 行"); exit 1 }

Fs fs create
# 不保留空间：测试结果不取决于运行机器上还剩多少磁盘空间。
Fs fs reserve 0
Fs location add --enable d1 --driver local-dir -c "path=$work\disk"

$log = "$work\mount.log"
$p = Start-Process $Exe -ArgumentList @("--db", $db, "mount", "X:") -PassThru `
    -RedirectStandardOutput $log -RedirectStandardError "$work\mount.err"
try {
    $deadline = (Get-Date).AddSeconds(40)
    while (-not (Test-Path "X:\") -and (Get-Date) -lt $deadline) {
        if ($p.HasExited) { throw "挂载进程提前退出：$(Get-Content "$work\mount.err" -Raw)" }
        Start-Sleep -Milliseconds 300
    }
    Check (Test-Path "X:\") "盘符 X: 出现"

    Set-Content -Path X:\a.txt -Value "hello" -NoNewline
    Check ((Get-Content X:\a.txt -Raw) -eq "hello") "写入并读回小文件"

    New-Item -ItemType Directory X:\d | Out-Null
    Copy-Item X:\a.txt X:\d\b.txt
    Rename-Item X:\d\b.txt c.txt
    Check ((Get-ChildItem X:\d).Name -contains "c.txt") "建目录、复制、改名"
    Check (-not (Test-Path X:\d\b.txt)) "改名后旧名消失"

    $big = "$work\big.bin"
    $bytes = New-Object byte[] (5MB); (New-Object Random 7).NextBytes($bytes)
    [IO.File]::WriteAllBytes($big, $bytes)
    Copy-Item $big X:\big.bin
    Check ((Get-FileHash $big).Hash -eq (Get-FileHash X:\big.bin).Hash) "5 MB 文件内容一致"
    Check ((Get-Item X:\big.bin).Length -eq 5MB) "文件长度"

    Set-Content -LiteralPath "X:\中文 名.txt" -Value "x"
    Check (Test-Path "X:\中文 名.txt") "中文和空格的文件名"

    Remove-Item X:\d -Recurse
    Check (-not (Test-Path X:\d)) "递归删除目录"
    Remove-Item X:\a.txt
    Check (-not (Test-Path X:\a.txt)) "删除文件"
} catch {
    # 把原因放进 GitHub 的注解里，不登录也能读到。
    Annotate ("冒烟测试失败：" + $_.Exception.Message + " @ " + $_.InvocationInfo.ScriptLineNumber)
    foreach ($f in @("$work\mount.log", "$work\mount.err")) {
        if (Test-Path $f) { Annotate ($f + ": " + (Get-Content $f -Raw)) }
    }
    throw
} finally {
    if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }
}

# 第二部分：一个运行中的 serve 同时管理多个挂载（子目录、只读），命令行的请求转给它。
# 常驻进程拿到锁之后才写连接信息文件；第一部分被强行结束的 mount 留下的旧文件先删掉，
# 文件出现就说明 serve 起来了。不看输出的文字：没有常驻进程时 mounts 也成功。
$addr = "$db.daemon.addr"
Remove-Item $addr -ErrorAction SilentlyContinue
$srv = Start-Process $Exe -ArgumentList @("--db", $db, "serve", "--listen", "127.0.0.1:0") -PassThru `
    -RedirectStandardOutput "$work\serve.out" -RedirectStandardError "$work\serve.err"
try {
    $deadline = (Get-Date).AddSeconds(40)
    $up = $false
    while (-not $up -and (Get-Date) -lt $deadline) {
        if ($srv.HasExited) { throw "serve 提前退出：$(Get-Content "$work\serve.err" -Raw)" }
        if (Test-Path $addr) {
            & $Exe --db $db mounts *> $null
            $up = ($LASTEXITCODE -eq 0)
        }
        if (-not $up) { Start-Sleep -Milliseconds 300 }
    }
    Check $up "serve 起来了，命令行能连上它"

    Fs file mkdir /a
    Set-Content -Path "$work\x.txt" -Value "in a" -NoNewline
    Fs file put /a/x.txt --file "$work\x.txt"
    Fs mount Y: --subtree /a
    Fs mount Z: --read-only
    $deadline = (Get-Date).AddSeconds(20)
    while (-not ((Test-Path "Y:\") -and (Test-Path "Z:\")) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 300 }
    Check ((Test-Path "Y:\") -and (Test-Path "Z:\")) "两个盘符同时出现"
    Check ((Get-Content Y:\x.txt -Raw) -eq "in a") "子目录挂载里看到文件，且它就是根"
    Check (Test-Path Z:\a\x.txt) "整个文件系统的挂载里文件在 a 目录下"
    $blocked = $false
    try { Set-Content -Path Z:\new.txt -Value "x" -ErrorAction Stop } catch { $blocked = $true }
    Check $blocked "只读挂载不能写"
    Set-Content -Path Y:\y.txt -Value "via Y" -NoNewline
    Check ((Get-Content Z:\a\y.txt -Raw) -eq "via Y") "在一个挂载里写，另一个立刻看到"
    $listed = @(& $Exe --db $db mounts)
    Check ($listed.Count -eq 2) "mounts 列出两个挂载"

    Fs umount Y:
    $deadline = (Get-Date).AddSeconds(20)
    while ((Test-Path "Y:\") -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 300 }
    Check (-not (Test-Path "Y:\")) "卸载后盘符消失"
    Check (Test-Path "Z:\") "另一个挂载不受影响"
    $listed = @(& $Exe --db $db mounts)
    Check ($listed.Count -eq 1) "mounts 只剩一个"
} catch {
    Annotate ("第二部分失败：" + $_.Exception.Message + " @ " + $_.InvocationInfo.ScriptLineNumber)
    foreach ($f in @("$work\serve.out", "$work\serve.err")) {
        if (Test-Path $f) { Annotate ($f + ": " + (Get-Content $f -Raw)) }
    }
    throw
} finally {
    if (-not $srv.HasExited) { Stop-Process -Id $srv.Id -Force }
}
Write-Host "全部通过"
