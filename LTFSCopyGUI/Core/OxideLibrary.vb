Imports System.IO
Imports System.Reflection
Imports System.Runtime.InteropServices

' Keep the selected module loaded for the process lifetime. Native contexts and
' SafeHandle finalizers must always return to the DLL that created them.
Friend NotInheritable Class OxideLibrary
    Private Shared ReadOnly Current As New Lazy(Of OxideLibrary)(AddressOf SelectLibrary)
    Private ReadOnly Handle As IntPtr
    Private ReadOnly FilePath As String
    Private ReadOnly FullVersion As Boolean

    <DllImport("kernel32.dll", ExactSpelling:=True, CharSet:=CharSet.Ansi)>
    Private Shared Function GetProcAddress(moduleHandle As IntPtr, name As String) As IntPtr
    End Function

    <DllImport("kernel32.dll", ExactSpelling:=True)>
    Private Shared Function SetThreadErrorMode(mode As UInteger, ByRef previous As UInteger) As Boolean
    End Function

    Private Delegate Function VersionQuery() As UInteger

    Private Sub New(address As IntPtr, path As String, full As Boolean)
        Handle = address
        FilePath = path
        FullVersion = full
    End Sub

    Friend Shared ReadOnly Property SelectedPath As String
        Get
            Return Current.Value.FilePath
        End Get
    End Property

    Friend Shared ReadOnly Property SupportsShell As Boolean
        Get
            Return Current.Value.FullVersion AndAlso Environment.OSVersion.Version.Major >= 10 AndAlso
                File.Exists(Path.Combine(AppDomain.CurrentDomain.BaseDirectory, "ltfs_shell_ipc.dll"))
        End Get
    End Property

    Friend Shared Function Bind(Of T As Class)(name As String) As T
        Return Marshal.GetDelegateForFunctionPointer(Of T)(GetProcAddress(Current.Value.Handle, name))
    End Function

    Private Shared Function SelectLibrary() As OxideLibrary
        Dim failures As New List(Of String)
        Dim previous As UInteger
        ' SEM_FAILCRITICALERRORS suppresses the OS missing-dependency dialog on this thread.
        Dim changed = SetThreadErrorMode(1UI, previous)
        Try
            For Each fileName In {"ltfscopy_oxide.dll", "ltfscopy_oxide_win7.dll"}
                Dim full = fileName = "ltfscopy_oxide.dll"
                Dim filePath = Path.Combine(AppDomain.CurrentDomain.BaseDirectory, fileName)
                Dim result = Native.NativeMethods.LoadNativeLibrary(filePath)
                If Not result.Succeeded Then
                    failures.Add($"{filePath} (Win32 {result.Win32Error})")
                    Continue For
                End If
                Dim problem = CheckExports(result.Handle, full)
                If problem Is Nothing Then Return New OxideLibrary(result.Handle, filePath, full)
                Native.NativeMethods.FreeLibrary(result.Handle)
                failures.Add($"{filePath} ({problem})")
            Next
        Finally
            If changed Then
                Dim ignored As UInteger
                SetThreadErrorMode(previous, ignored)
            End If
        End Try
        Throw New DllNotFoundException(String.Join(Environment.NewLine, failures))
    End Function

    Private Shared Function CheckExports(address As IntPtr, full As Boolean) As String
        Const flags As BindingFlags = BindingFlags.Public Or BindingFlags.NonPublic Or BindingFlags.Static
        ' Validate before publishing the handle. Reading metadata does not initialize the bindings.
        For Each group In {GetType(NativeSchemaXml), GetType(DirectTapeCopyNative),
                           GetType(RustFastReaderProvider).GetNestedType("NativeMethods", BindingFlags.NonPublic)}
            For Each field In group.GetFields(flags)
                If GetType([Delegate]).IsAssignableFrom(field.FieldType) AndAlso
                    GetProcAddress(address, field.Name) = IntPtr.Zero Then Return field.Name
            Next
        Next
        If full Then
            For Each name In {"DllCanUnloadNow", "DllGetClassObject"}
                If GetProcAddress(address, name) = IntPtr.Zero Then Return name
            Next
            For Each method In GetType(ShellFolderMount).GetMethods(flags)
                If method.IsDefined(GetType(DllImportAttribute), False) AndAlso
                    GetProcAddress(address, method.Name) = IntPtr.Zero Then Return method.Name
            Next
        End If
        Dim reader = Marshal.GetDelegateForFunctionPointer(Of VersionQuery)(GetProcAddress(address, "lfr_abi_version"))
        Dim bridge = Marshal.GetDelegateForFunctionPointer(Of VersionQuery)(GetProcAddress(address, "lfr_bridge_abi_version"))
        If reader() <> RustFastReaderProvider.AbiVersion OrElse bridge() <> DirectTapeCopyNative.BridgeAbiVersion Then Return "ABI mismatch"
        Return Nothing
    End Function
End Class
