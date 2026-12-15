# Load the installer without downloading binaries or editing the registry.
. "$PSScriptRoot\..\install.ps1" -Version v0.0.0 -DryRun
$bin = 'C:\Programs\senate\bin'
$old = 'D:\Application\senate\bin'
$expected = "$bin;$old;C:\Tools"
foreach ($path in @("$old;C:\Tools", "$old;$bin;C:\Tools", "$bin\;$old;C:\Tools;C:\PROGRAMS\senate\bin", $expected)) {
    if ((Get-SenatePath $path $bin) -cne $expected) { throw "Incorrect PATH order for $path" }
}
if ((Get-SenatePath '' $bin) -cne $bin) { throw 'Empty PATH failed' }
if ((Get-SenatePath $null $bin) -cne $bin) { throw 'Null PATH failed' }
