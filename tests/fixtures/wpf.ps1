# Test window: WPF with nested unnamed layout containers and a non-virtualized grid.
param([int]$X = 60, [int]$Y = 60, [string]$Title = "OC Fixture WPF", [int]$Rows = 150)
Add-Type -AssemblyName PresentationFramework, PresentationCore, WindowsBase
$rowsXaml = (1..$Rows | ForEach-Object {
  "<Border Padding='2'><StackPanel Orientation='Horizontal'><CheckBox Content='Row $_' Width='120'/>" +
  "<TextBox Width='160' Text='value $_'/><Button Content='Edit $_' Width='80'/><Button Content='Delete $_' Width='80'/>" +
  "<TextBlock Text='note $_' Margin='8,0'/></StackPanel></Border>" }) -join "`n"
[xml]$xaml = @"
<Window xmlns='http://schemas.microsoft.com/winfx/2006/xaml/presentation' Title='$Title' Left='$X' Top='$Y'
  Width='900' Height='700' WindowStartupLocation='Manual' ShowActivated='False' ShowInTaskbar='False'>
  <DockPanel><Menu DockPanel.Dock='Top'><MenuItem Header='File'><MenuItem Header='Open'/><MenuItem Header='Close'/></MenuItem>
  <MenuItem Header='Edit'/></Menu><Slider DockPanel.Dock='Top' Maximum='100' Value='25' AutomationProperties.Name='Volume'/>
  <TabControl><TabItem Header='Rows'><ScrollViewer><StackPanel>$rowsXaml</StackPanel></ScrollViewer></TabItem>
  <TabItem Header='Other'><TextBlock Text='Second tab body'/></TabItem></TabControl></DockPanel></Window>
"@
$win = [Windows.Markup.XamlReader]::Load((New-Object Xml.XmlNodeReader $xaml))
[void]$win.ShowDialog()
