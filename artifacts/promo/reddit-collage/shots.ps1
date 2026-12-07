# SPDX-FileCopyrightText: 2026 Woflo Labs
# SPDX-License-Identifier: GPL-3.0-or-later
# Real app frames for the collage, through the README harness (crates/neuron-app/src/readme_shots.rs):
# each scene in its own process, an empty run root, the software renderer at 2x.
#   .\shots.ps1 -Exe <neuron_app test exe> [-Out D:\build-cache\promo\reddit\app]
param(
    [Parameter(Mandatory)] [string]$Exe,
    [string]$Out = 'D:\build-cache\promo\reddit\app'
)
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $Out | Out-Null
$takes = @(
    @{ name = 'lighting'; scene = 'lighting'; w = 1240; h = 800 },
    @{ name = 'lighting-tall'; scene = 'lighting'; w = 1240; h = 2400 },
    @{ name = 'device'; scene = 'device'; w = 1240; h = 800 },
    @{ name = 'input'; scene = 'input'; w = 1240; h = 800 },
    @{ name = 'profiles'; scene = 'profiles'; w = 1240; h = 900 },
    @{ name = 'check'; scene = 'check'; w = 1000; h = 560 },
    @{ name = 'check-rest'; scene = 'check'; w = 1000; h = 560; check = 'rest' },
    @{ name = 'share'; scene = 'share'; w = 1240; h = 900 },
    @{ name = 'share-palette'; scene = 'share'; w = 1240; h = 900; share = 'palette' }
)
foreach ($t in $takes) {
    $run = Join-Path $env:TEMP ("neuron-shot-" + [guid]::NewGuid())
    New-Item -ItemType Directory -Force $run | Out-Null
    $env:NEURON_RUN_DIR = $run
    $env:SLINT_BACKEND = 'winit-software'
    $env:SLINT_SCALE_FACTOR = '2'
    $env:NEURON_SHOT_SCENE = $t.scene
    $env:NEURON_SHOT_OUT = Join-Path $Out ($t.name + '.png')
    $env:NEURON_SHOT_W = "$($t.w)"
    $env:NEURON_SHOT_H = "$($t.h)"
    $env:NEURON_SHOT_SHARE = if ($t.share) { $t.share } else { '' }
    $env:NEURON_SHOT_CHECK = if ($t.check) { $t.check } else { '' }
    & $Exe --ignored --exact readme_shots::shot | Out-Null
    Write-Host "$($t.name): $(if (Test-Path $env:NEURON_SHOT_OUT) { 'ok' } else { 'MISSING' })"
    Remove-Item -Recurse -Force $run
}
