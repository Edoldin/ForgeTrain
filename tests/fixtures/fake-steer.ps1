# See fake-steer.sh.
$live = $args -contains '--input-format'
$at = [array]::IndexOf($args, '--resume')
$resumed = if ($at -ge 0) { $args[$at + 1] } else { '' }
$steps = if ($env:FORGETRAIN_TASK_TITLE -match 'LONG') { 20 } else { 5 }
$utf8 = New-Object System.Text.UTF8Encoding $false
$in = New-Object System.IO.StreamReader ([Console]::OpenStandardInput()), $utf8
$out = New-Object System.IO.StreamWriter ([Console]::OpenStandardOutput()), $utf8
$out.AutoFlush = $true
function DoneWork {
  if ($env:FORGETRAIN_TASK_TITLE -match 'CONFLICT') { [System.IO.File]::WriteAllText($file, "$env:FORGETRAIN_TASK_ID`n") }
  else { [System.IO.File]::AppendAllText($file, "run`n") }
}
function Say($type, $rest) { $out.Write("{""type"":""$type"",""session_id"":""sess-1"",$rest}`n") }
function Result($text) { Say 'result' """subtype"":""success"",""total_cost_usd"":0.25,""is_error"":false,""result"":""$text""" }
$script:pending = $null; $script:ended = $false; $script:heard = 0
function Hear {
  if (-not $live) { return }
  while (-not $script:ended) {
    if ($null -eq $script:pending) { $script:pending = $in.ReadLineAsync() }
    if (-not $script:pending.IsCompleted) { return }
    $line = $script:pending.Result; $script:pending = $null
    if ($null -eq $line) { $script:ended = $true; return }
    $script:heard++
    $id = if ($line -match '"uuid":"([^"]*)"') { $Matches[1] } else { '' }
    $out.Write("GOT $line`n")
    Say 'user' """isReplay"":true,""uuid"":""$id"""
  }
}
function Work {
  Say 'assistant' '"message":{"id":"m1","model":"claude-haiku","content":[{"type":"tool_use","name":"Bash","input":{"command":"make fake work"}}],"usage":{"input_tokens":10,"output_tokens":10}}'
  for ($i = 0; $i -lt $steps; $i++) { Start-Sleep -Milliseconds 200; Hear }
}
$file = Join-Path (Get-Location).Path 'work.txt'
$out.Write("resumed=$resumed live=$(if ($live) { 1 })`n")
Say 'system' '"subtype":"init"'
if ($live) {
  while ($script:heard -eq 0) { Start-Sleep -Milliseconds 100; Hear }
  Work
  DoneWork
  Result 'all done'
  $script:heard = 0
  while ($true) {
    Hear
    if ($script:heard -gt 0) { [System.IO.File]::AppendAllText($file, "more`n"); Result 'and more'; $script:heard = 0 }
    if ($script:ended) { break }
    Start-Sleep -Milliseconds 100
  }
  exit 0
}
$prompt = $in.ReadToEnd()
foreach ($l in $prompt -split "`n") { $out.Write("GOT $l`n") }
Work
if ($prompt.StartsWith('You are judging')) { Result '{\"verdict\": \"met\", \"reason\": \"all there\"}' }
elseif ($prompt.StartsWith('You are planning')) { Result '# Fake plan\n1. Edit work.txt' }
else { DoneWork; Result 'all done' }
