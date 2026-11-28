# Draws the app icon and writes icon.png and a multi-size icon.ico.
# A grey tile with a plain bold "X" in the middle and a red recording dot in a bottom corner. The letter is
# set in an ordinary typeface on purpose, so it is not X's trademarked logo.
# Run from this folder: powershell -ExecutionPolicy Bypass -File make-icons.ps1 [-Badge left|right] [-OutDir <folder>]
param([string]$Badge = "right", [string]$OutDir = "")
Add-Type -AssemblyName System.Drawing

function New-RoundRect([single]$x, [single]$y, [single]$w, [single]$h, [single]$r) {
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = [Math]::Min($r * 2, [Math]::Min($w, $h))
    $path.AddArc($x, $y, $d, $d, 180, 90)
    $path.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $path.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $path.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $path.CloseFigure()
    return $path
}

function New-LetterX([single]$height) {
    $installed = (New-Object System.Drawing.Text.InstalledFontCollection).Families | ForEach-Object Name
    $name = @("Segoe UI Black", "Arial Black", "Segoe UI") | Where-Object { $installed -contains $_ } | Select-Object -First 1
    $style = if ($name -eq "Segoe UI") { [System.Drawing.FontStyle]::Bold } else { [System.Drawing.FontStyle]::Regular }
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $path.AddString("X", (New-Object System.Drawing.FontFamily $name), [int]$style, 100, (New-Object System.Drawing.PointF 0, 0), [System.Drawing.StringFormat]::GenericTypographic)
    # Scale the glyph's own outline, not its line box, to the wanted height.
    $bounds = $path.GetBounds()
    $scale = $height / $bounds.Height
    $matrix = New-Object System.Drawing.Drawing2D.Matrix
    $matrix.Translate(-$bounds.X, -$bounds.Y)
    $matrix.Scale($scale, $scale, [System.Drawing.Drawing2D.MatrixOrder]::Append)
    $path.Transform($matrix)
    return $path
}

function New-IconBitmap([int]$size) {
    $s = [single]$size
    $bitmap = New-Object System.Drawing.Bitmap $size, $size
    $g = [System.Drawing.Graphics]::FromImage($bitmap)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)

    # Grey tile, lighter at the top left.
    $tile = New-RoundRect 0 0 $s $s ($s * 0.22)
    $top = [System.Drawing.Color]::FromArgb(255, 107, 114, 128)
    $bottom = [System.Drawing.Color]::FromArgb(255, 55, 65, 81)
    $brush = New-Object System.Drawing.Drawing2D.LinearGradientBrush (New-Object System.Drawing.PointF 0, 0), (New-Object System.Drawing.PointF $s, $s), $top, $bottom
    $g.FillPath($brush, $tile)

    # The X, in the middle of the tile.
    $letter = New-LetterX ($s * 0.50)
    $bounds = $letter.GetBounds()
    $move = New-Object System.Drawing.Drawing2D.Matrix
    $move.Translate(($s - $bounds.Width) / 2, ($s - $bounds.Height) / 2)
    $letter.Transform($move)
    $white = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::White)
    $g.FillPath($white, $letter)

    # Recording badge in a bottom corner: a red dot ringed in white, so it reads on the purple.
    $dot = $s * 0.26; $ring = [Math]::Max(1, $s * 0.03)
    $x = if ($script:Badge -eq "right") { $s * 0.68 } else { $s * 0.06 }
    $y = $s * 0.68
    $g.FillEllipse($white, $x - $ring, $y - $ring, $dot + 2 * $ring, $dot + 2 * $ring)
    $red = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(255, 239, 68, 68))
    $g.FillEllipse($red, $x, $y, $dot, $dot)
    $g.Dispose()
    return $bitmap
}

function Get-PngBytes($bitmap) {
    $stream = New-Object System.IO.MemoryStream
    $bitmap.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
    return , $stream.ToArray()
}

# Small icon images as classic 32-bit bitmaps: unlike PNG entries, every part of Windows can read them.
function Get-DibBytes($bitmap) {
    $n = $bitmap.Width
    $stream = New-Object System.IO.MemoryStream
    $w = New-Object System.IO.BinaryWriter $stream
    $maskRow = [int]([Math]::Ceiling($n / 32.0) * 4)
    $w.Write([UInt32]40); $w.Write([Int32]$n); $w.Write([Int32]($n * 2)); $w.Write([UInt16]1); $w.Write([UInt16]32)
    $w.Write([UInt32]0); $w.Write([UInt32]($n * $n * 4 + $maskRow * $n)); $w.Write([Int32]0); $w.Write([Int32]0); $w.Write([UInt32]0); $w.Write([UInt32]0)
    for ($y = $n - 1; $y -ge 0; $y--) {
        for ($x = 0; $x -lt $n; $x++) {
            $c = $bitmap.GetPixel($x, $y)
            $w.Write([byte]$c.B); $w.Write([byte]$c.G); $w.Write([byte]$c.R); $w.Write([byte]$c.A)
        }
    }
    # The AND mask stays empty: the alpha channel already says what is transparent.
    $w.Write((New-Object byte[] ($maskRow * $n)))
    $w.Flush()
    return , $stream.ToArray()
}

$here = if ($OutDir) { $OutDir } else { Split-Path $MyInvocation.MyCommand.Path }
$large = New-IconBitmap 512
$large.Save((Join-Path $here "icon.png"), [System.Drawing.Imaging.ImageFormat]::Png)
$large.Dispose()

# Windows picks the size it needs; only the largest image is stored as PNG to keep the file small.
$sizes = 16, 24, 32, 48, 64, 128, 256
$images = foreach ($size in $sizes) {
    $b = New-IconBitmap $size
    if ($size -ge 256) { Get-PngBytes $b } else { Get-DibBytes $b }
    $b.Dispose()
}
$file = New-Object System.IO.MemoryStream
$writer = New-Object System.IO.BinaryWriter $file
$writer.Write([UInt16]0); $writer.Write([UInt16]1); $writer.Write([UInt16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $dimension = if ($sizes[$i] -ge 256) { 0 } else { $sizes[$i] }
    $writer.Write([byte]$dimension); $writer.Write([byte]$dimension); $writer.Write([byte]0); $writer.Write([byte]0)
    $writer.Write([UInt16]1); $writer.Write([UInt16]32)
    $writer.Write([UInt32]$images[$i].Length); $writer.Write([UInt32]$offset)
    $offset += $images[$i].Length
}
foreach ($image in $images) { $writer.Write($image) }
$writer.Flush()
[IO.File]::WriteAllBytes((Join-Path $here "icon.ico"), $file.ToArray())

