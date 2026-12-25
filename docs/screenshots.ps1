# Regenerate the images used by README.md from the offscreen UI snapshots.
#
#   cargo test --release render_snapshots -- --ignored     # writes target/snapshots/*.bmp + icon.rgba
#   powershell -File docs/screenshots.ps1                 # writes docs/images/*.png
#
# Each panel gets transparent padding and a hairline border, so its edge shows on
# both the light and the dark GitHub theme. The banner is the app icon plus a
# "GitSync" wordmark, drawn at 2x and downscaled for smooth edges.
param(
    [string]$Snapshots = (Join-Path (Split-Path $PSScriptRoot -Parent) 'target\snapshots'),
    [string]$Out = (Join-Path $PSScriptRoot 'images')
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$png = [System.Drawing.Imaging.ImageFormat]::Png
$argb = [System.Drawing.Imaging.PixelFormat]::Format32bppArgb
$hq = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
$offset = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
New-Item -ItemType Directory -Force -Path $Out | Out-Null

function Add-Frame([string]$src, [string]$dst, [int]$pad, [int]$border) {
    $img = [System.Drawing.Image]::FromFile($src)
    $bmp = New-Object System.Drawing.Bitmap(($img.Width + 2 * $pad), ($img.Height + 2 * $pad), $argb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.Clear([System.Drawing.Color]::Transparent)
    # Same pixel size: no resampling, so text stays crisp.
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::NearestNeighbor
    $g.PixelOffsetMode = $offset
    $g.DrawImage($img, $pad, $pad, $img.Width, $img.Height)
    $pen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(150, 128, 140, 160), $border)
    $pen.Alignment = [System.Drawing.Drawing2D.PenAlignment]::Inset
    $g.DrawRectangle($pen, $pad, $pad, $img.Width, $img.Height)
    $pen.Dispose(); $g.Dispose(); $img.Dispose()
    $bmp.Save($dst, $png)
    $bmp.Dispose()
}

# The exit window is a dev-time check only; it does not go into the README.
$skip = @('exit-light')
Get-ChildItem -Path $Snapshots -Filter *.bmp | Where-Object { $skip -notcontains $_.BaseName } | ForEach-Object {
    Add-Frame $_.FullName (Join-Path $Out ($_.BaseName + '.png')) 16 2
}

# The app icon: raw RGBA bytes from Bitmap::rgba(). GDI+ wants BGRA in memory.
$bytes = [System.IO.File]::ReadAllBytes((Join-Path $Snapshots 'icon.rgba'))
$size = [int][Math]::Sqrt($bytes.Length / 4)
for ($i = 0; $i -lt $bytes.Length; $i += 4) {
    $t = $bytes[$i]
    $bytes[$i] = $bytes[$i + 2]
    $bytes[$i + 2] = $t
}
$icon = New-Object System.Drawing.Bitmap($size, $size, $argb)
$rect = New-Object System.Drawing.Rectangle(0, 0, $size, $size)
$data = $icon.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::WriteOnly, $argb)
[System.Runtime.InteropServices.Marshal]::Copy($bytes, 0, $data.Scan0, $bytes.Length)
$icon.UnlockBits($data)

# Banner: icon + wordmark.
$S = 2
$h = 160 * $S
$iconSize = 160 * $S
$gap = 40 * $S
$em = 104 * $S
$style = [System.Drawing.FontStyle]::Bold
$font = New-Object System.Drawing.Font('Segoe UI', $em, $style, [System.Drawing.GraphicsUnit]::Pixel)
$fmt = [System.Drawing.StringFormat]::GenericTypographic
$probe = New-Object System.Drawing.Bitmap(8, 8)
$g0 = [System.Drawing.Graphics]::FromImage($probe)
$textWidth = $g0.MeasureString('GitSync', $font, [System.Drawing.PointF]::new(0, 0), $fmt).Width
$g0.Dispose(); $probe.Dispose()
$fam = $font.FontFamily
$ascent = $em * $fam.GetCellAscent($style) / $fam.GetEmHeight($style)
$cap = $em * 0.70    # cap height of Segoe UI is about 0.70 em

$w = $iconSize + $gap + [int][Math]::Ceiling($textWidth) + 4 * $S
$big = New-Object System.Drawing.Bitmap($w, $h, $argb)
$g = [System.Drawing.Graphics]::FromImage($big)
$g.Clear([System.Drawing.Color]::Transparent)
$g.InterpolationMode = $hq
$g.PixelOffsetMode = $offset
$g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAliasGridFit
$g.DrawImage($icon, 0, 0, $iconSize, $iconSize)
# Center the cap-to-baseline box on the icon, nudged down a little for the descender of "y".
$baseline = ($h / 2) + ($cap / 2) - ($em * 0.03)
$brush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(59, 130, 246))
$g.DrawString('GitSync', $font, $brush, [System.Drawing.PointF]::new(($iconSize + $gap), ($baseline - $ascent)), $fmt)
$brush.Dispose(); $font.Dispose(); $g.Dispose(); $icon.Dispose()

$banner = New-Object System.Drawing.Bitmap(($w / $S), ($h / $S), $argb)
$g2 = [System.Drawing.Graphics]::FromImage($banner)
$g2.InterpolationMode = $hq
$g2.PixelOffsetMode = $offset
$g2.Clear([System.Drawing.Color]::Transparent)
$g2.DrawImage($big, 0, 0, $banner.Width, $banner.Height)
$g2.Dispose(); $big.Dispose()
$banner.Save((Join-Path $Out 'banner.png'), $png)
$banner.Dispose()

Get-ChildItem $Out -Filter *.png | Sort-Object Name | ForEach-Object {
    '{0,-22} {1,9:N0} bytes' -f $_.Name, $_.Length
}
