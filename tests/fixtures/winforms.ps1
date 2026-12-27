# Test window: a settings-style form plus a long list. Shown without activation unless -Interactive.
# -Behind drops it below every other window.
param([int]$X = 40, [int]$Y = 40, [string]$Title = "OC Fixture Forms", [int]$Items = 600, [switch]$Interactive, [switch]$Behind)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -ReferencedAssemblies System.Windows.Forms @"
public class QuietForm : System.Windows.Forms.Form {
  public static bool Interactive;
  protected override bool ShowWithoutActivation { get { return !Interactive; } }
  [System.Runtime.InteropServices.DllImport("user32.dll")]
  static extern bool SetWindowPos(System.IntPtr h, System.IntPtr after, int x, int y, int w, int t, uint flags);
  // HWND_BOTTOM without moving, sizing or activating.
  public void Lower() { SetWindowPos(Handle, (System.IntPtr)1, 0, 0, 0, 0, 0x13); }
  protected override System.Windows.Forms.CreateParams CreateParams {
    get { var p = base.CreateParams; if (!Interactive) p.ExStyle |= 0x08000000; return p; } }
}
"@
[Windows.Forms.Application]::EnableVisualStyles()
[QuietForm]::Interactive = [bool]$Interactive
$f = New-Object QuietForm
$f.Text = $Title; $f.StartPosition = 'Manual'; $f.ShowInTaskbar = $false
$f.Location = New-Object Drawing.Point $X, $Y; $f.ClientSize = New-Object Drawing.Size 1100, 720
function Add($type, $text, $x, $y, $w, $h) {
  $c = New-Object "System.Windows.Forms.$type"
  $c.Text = $text; $c.Name = ($text -replace '\W', '') + $type
  $c.SetBounds($x, $y, $w, $h); $f.Controls.Add($c); $c
}
$status = Add Label "Status: ready" 20 680 400 24
$n = 0
$save = Add Button "Save as" 20 20 110 30
$save.add_Click({ $script:n++; $status.Text = "Status: saved $script:n" })
$slow = Add Button "Slow load" 140 20 110 30
$timer = New-Object Windows.Forms.Timer; $timer.Interval = 700
$timer.add_Tick({ $timer.Stop(); $status.Text = "Status: load complete" })
$slow.add_Click({ $status.Text = "Status: loading"; $timer.Start() })
$rename = Add Button "Rename me" 260 20 110 30
$remove = Add Button "Remove next" 380 20 110 30
$victim = Add Button "Victim" 500 20 110 30
$rename.add_Click({ $rename.Text = "Renamed" })
$remove.add_Click({ $f.Controls.Remove($victim); $victim.Dispose() })
$off = Add Button "Disabled one" 620 20 110 30; $off.Enabled = $false
$hang = Add Button "Hang 20s" 740 20 110 30
$hang.add_Click({ Start-Sleep 20 })
$user = Add TextBox "" 20 60 300 24; $user.AccessibleName = "User name"
$pass = Add TextBox "" 340 60 300 24; $pass.AccessibleName = "Password"; $pass.UseSystemPasswordChar = $true
$pass.Text = "hunter2secret"
$upper = Add TextBox "" 660 60 200 24; $upper.AccessibleName = "Limited"; $upper.MaxLength = 5
$upper.add_TextChanged({ if ($upper.Text -cne $upper.Text.ToUpper()) { $upper.Text = $upper.Text.ToUpper() } })
foreach ($i in 0..39) {
  $c = Add CheckBox "Option $i" (20 + 200 * ($i % 4)) (100 + 26 * [Math]::Floor($i / 4)) 180 24
  $c.Checked = ($i % 3 -eq 0)
}
$list = New-Object Windows.Forms.ListBox; $list.Name = "Records"; $list.AccessibleName = "Records"
$list.SetBounds(820, 100, 260, 560); 1..$Items | ForEach-Object { [void]$list.Items.Add("Record number $_") }
$f.Controls.Add($list)
$tree = New-Object Windows.Forms.TreeView; $tree.AccessibleDescription = "Folders"; $tree.SetBounds(20, 380, 380, 280)
foreach ($i in 1..15) { $p = $tree.Nodes.Add("Folder $i"); foreach ($j in 1..6) { [void]$p.Nodes.Add("File $i.$j") } }
$tree.Nodes[0].Expand(); $f.Controls.Add($tree)
if ($Behind) { $f.add_Shown({ $f.Lower() }) }
[Windows.Forms.Application]::Run($f)
