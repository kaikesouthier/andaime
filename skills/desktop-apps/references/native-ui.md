# WPF, WinUI, Windows Forms, Qt/QML, sharp screens

## .NET and XAML

- On Linux or macOS `dotnet build -p:EnableWindowsTargeting=true` compiles WPF and Windows Forms projects for .NET, not for
  .NET Framework. That is a check only: nothing starts there, so report the screens as not looked at, and
  build the release on Windows, or it opens a console window and has no icon.
- `Properties.Settings` keeps its file in a folder with the version number in its path. Without one call of
  `Settings.Default.Upgrade()` after an update, the new version starts with defaults. Keep a mark that it was done, or it
  brings old values back at each start.
- WinUI `{x:Bind}` reads once and never again: its default is `OneTime`. Write `Mode=OneWay` or `TwoWay` for all that changes.
  `{Binding}` is `OneWay` there. The class must raise `PropertyChanged`; a list must be an `ObservableCollection`.
- `TextBox.Text` writes back when the field loses focus, in WPF and WinUI. A save by key press, or a default button on Enter,
  stores the old text. Set `UpdateSourceTrigger=PropertyChanged`, or in WPF call `UpdateSource()` before saving. See it: type,
  press Ctrl+S without leaving the field, open the file.
- A wrong name in a WPF `{Binding}` throws nothing, the place stays empty. Without a debugger it is not even written down.
  Make it a failing test:

  ```csharp
  PresentationTraceSources.Refresh();                       // without this line nothing is reported
  var log = new StringWriter();
  PresentationTraceSources.DataBindingSource.Listeners.Add(new TextWriterTraceListener(log));
  PresentationTraceSources.DataBindingSource.Switch.Level = SourceLevels.Error;
  // open each window with real data, let the dispatcher run empty; log must not contain "Data Error"
  ```

- A list in a `StackPanel`, a `ScrollViewer` or a row with `Height="Auto"` builds every row at once (WPF, 3,000 entries: 3,000
  rows, against 16 in a `Grid`). Give it a row with `Height="*"`. See it: count the containers that exist, or open it with
  50,000 entries.
- Rows are used again while scrolling. "Open", "selected", "ticked" belong to the data, not to the row.
- Controls and bound lists belong to the thread that made them. After `await` in an event handler you are back on it, inside
  `Task.Run` you are not. WPF: `Dispatcher.InvokeAsync`; WinUI: `DispatcherQueue.TryEnqueue`. A list filled by another thread
  needs `BindingOperations.EnableCollectionSynchronization`, called on the window's thread. `.Result` and `.Wait()` there
  can block for ever.
- Colours through `DynamicResource` (WPF) or `ThemeResource` (WinUI). `StaticResource` keeps the old colour when the theme
  changes while the program runs.
- Widths of buttons and labels are `Auto` or a minimum. A longer language must fit; try a third more text.

## Qt and QML

- An assignment in JavaScript ends a binding: after `box.width = 10` it no longer follows its parent. Use a state, or
  `Qt.binding(function() { ... })`. Lost bindings are shown by `QT_LOGGING_RULES="qt.qml.binding.removal.info=true" ./app`;
  some are on purpose.
- Children of a `RowLayout`, `ColumnLayout` or `GridLayout` take `Layout.preferredWidth`, `Layout.fillWidth`, never `anchors`.
- Rows of a `ListView` are destroyed when they scroll away. State goes into the model.
- The native Windows and macOS styles cannot be changed. Your own `background` or `contentItem` needs the style Basic,
  Fusion, Imagine, Material or Universal.
- C++ objects reach QML through required properties or singletons. QML files stand in `qt_add_qml_module` (`QML_FILES`,
  `RESOURCES`), or the program finds them only on your machine.
- A QML error leaves a running process without a window. Connect `QQmlApplicationEngine::objectCreationFailed` (from 6.4)
  to `exit(-1)`. In tests, `TypeError`, `ReferenceError` or `Cannot` on stderr is a failure.
- Check: `cmake --build build --target all_qmllint`, then start with `QT_QPA_PLATFORM=offscreen` or under `xvfb-run -a`.
- Shipping for Windows: `windeployqt --qmldir <folder with the .qml files> app.exe`. Without `--qmldir` the QML modules are
  missing. Install the official VC++ redistributable with it. Start the result where no Qt is installed.

## Sharp at every scaling

| Technique | Without your work | What to do | Test on one screen |
|---|---|---|---|
| Win32 | stretched and blurred | manifest `PerMonitorV2`; on `WM_DPICHANGED` take the rectangle it brings; `GetSystemMetricsForDpi` instead of `GetSystemMetrics` | change the scaling while it runs |
| WPF | sharp on the main screen only | manifest, see below | the same |
| Windows Forms, .NET 6 or later | `SystemAware`, as WPF | `<ApplicationHighDpiMode>PerMonitorV2</ApplicationHighDpiMode>` in the project, `ApplicationConfiguration.Initialize()` in `Main` | the same |
| Windows Forms, .NET Framework 4.7 or later | stretched and blurred | `app.config`: section `System.Windows.Forms.ApplicationConfigurationSection` with `DpiAwareness` = `PerMonitorV2`; manifest: Windows 10 as `supportedOS`, no `dpiAware`, which would win | the same |
| Qt 6 | right by itself | pictures as `x.png` and `x@2x.png`, or SVG; own OpenGL drawing uses `devicePixelRatio` | `QT_SCALE_FACTOR=1.5` |
| GTK 3, WebKitGTK | right by itself | pictures as SVG | `GDK_SCALE=2`, whole numbers only |
| Electron | right by itself | `screen` and window sizes are logical; native code wants real pixels | `--force-device-scale-factor=1.5` |

`app.manifest` for WPF with .NET, or .NET Framework from 4.8. For 4.6.2 to 4.7.2 write `PerMonitor` alone: Windows reads this
list, not .NET, and would take the first word. A project for an older .NET Framework also needs
`Switch.System.Windows.DoNotScaleForDpiChanges=false` under `AppContextSwitchOverrides` in `app.config`.

```xml
<application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings>
  <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
  <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true</dpiAware>
</windowsSettings></application>
```

- Switching an old program over changes the look of every window. Make it a change of its own and look at each one.
- The project must name the manifest (`<ApplicationManifest>app.manifest</ApplicationManifest>`), or it is only a file.
- Numbers in pixels in the code are the usual cause of small or cut windows. Search for them, and for sizes kept in a
  variable since the start.
- Icons: an `.ico` with several sizes (16, 24, 32, 48, 256). One picture made smaller looks dirty at 16.
- Two screens with different scaling show most faults: drag the window across, start on each. A virtual screen cannot show
  that; say in the report that it is open.

Sources: learn.microsoft.com (win32/hidpi, x-bind-markup-extension, wpf/advanced, high-dpi-support-in-windows-forms,
netsdk1100), doc.qt.io/qt-6 (highdpi,
qtquick-bestpractices, qtqml-syntax-propertybinding, windows-deployment), docs.gtk.org/gtk3/x11.html.
