Imports System.IO
Imports System.Runtime.InteropServices
Imports System.Text
Imports System.Threading

' VB owns the UI lifetime and explicit transfer dialogs; metadata stays entirely in Rust.
Friend NotInheritable Class ShellFolderMount
    Implements IDisposable

    Friend Shared ReadOnly IsSupported As Boolean = OxideLibrary.SupportsShell
    Private Const NativeDll As String = "ltfscopy_oxide.dll"
    Private ReadOnly _owner As LTFSWriter
    Private ReadOnly _drive As Byte() = Encoding.UTF8.GetBytes(Guid.NewGuid().ToString("N"))
    Private ReadOnly _index As ltfsindex
    Private ReadOnly _snapshot As LazySchemaStore
    Private ReadOnly _canTransfer As Boolean
    Private ReadOnly _timer As New Windows.Forms.Timer With {.Interval = 250}
    Private _published As Boolean
    Private _disposed As Integer
    Private _buffer(4095) As Byte

    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_register(directory As Byte(), length As UInteger) As Integer
    End Function
    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_unregister() As Integer
    End Function
    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_mount_ex(drive As Byte(), driveLength As UInteger, label As Byte(), labelLength As UInteger,
                                      store As IntPtr, rootOffset As Long, canTransfer As UInteger) As Integer
    End Function
    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_unmount(drive As Byte(), length As UInteger) As Integer
    End Function
    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_last_error(output As Byte(), capacity As UInteger, ByRef written As UInteger) As Integer
    End Function

    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_drop_offer(buffer As Byte(), length As UInteger) As Integer
    End Function

    Private Shared Function NativeFailure() As IOException
        Dim bytes(8191) As Byte
        Dim written As UInteger
        If ltsh_last_error(bytes, CUInt(bytes.Length), written) = 0 AndAlso written <= bytes.Length Then
            Return New IOException(Encoding.UTF8.GetString(bytes, 0, CInt(written)))
        End If
        Return New IOException(LTFSWriter.ShellText("ShellOperationFailed"))
    End Function

    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_next_command(drive As Byte(), driveLength As UInteger, output As Byte(),
                                             capacity As UInteger, ByRef written As UInteger, ByRef operation As UInteger) As Integer
    End Function

    ' Serialize the current indexed entries, including edits. Pending writes belong to
    ' the live Writer and are not part of the browsing snapshot.
    Friend Shared Function PrepareSnapshot(index As ltfsindex, store As LazySchemaStore) As ltfsindex.directory
        Dim path = LazySchemaStore.CreateTempFilePath("shell")
        Try
            If store Is Nothing Then
                NativeSchemaXml.WriteEagerIndex(index, path)
            Else
                store.WriteSchemaNative(index, path, True)
            End If
            Dim root = NativeSchemaXml.LoadDirectory(path)
            If root Is Nothing OrElse Not root.HasLazyRecord Then Throw New IOException(LTFSWriter.ShellText("ShellCreateFailed"))
            Return root
        Finally
            IO.File.Delete(path)
        End Try
    End Function

    ' Publish read-only captions for every Writer, including index-only mounts.
    Private Shared Function MountLabel(displayName As String, online As Boolean, volumeId As Guid) As Byte()
        If Not online Then displayName = LTFSWriter.ShellText("ShellBrowseOnly", displayName)
        Dim fields As New List(Of String) From {displayName, "open=" & LTFSWriter.ShellText("ShellOpen")}
        ' Keep Explorer view settings independent of the temporary drive ID.
        If volumeId <> Guid.Empty Then fields.Add("viewid=" & volumeId.ToString("N"))
        For Each key In {"Name", "Size", "Modified", "Created", "Accessed", "Properties"}
            fields.Add(key.ToLowerInvariant() & "=" & LTFSWriter.ShellText("Shell" & key))
        Next
        If Not online Then Return Encoding.UTF8.GetBytes(String.Join(ChrW(0), fields))
        For Each verb In {"copy", "cut", "paste", "export", "import", "delete", "rename", "newfolder", "extracthere"}
            Dim caption = LTFSWriter.ShellText("Shell" & Char.ToUpperInvariant(verb(0)) & verb.Substring(1))
            fields.Add(verb & "=" & caption)
        Next
        Return Encoding.UTF8.GetBytes(String.Join(ChrW(0), fields))
    End Function

    ' Registration is shared by every Writer in this desktop session. Keep a new mount
    ' from racing the last Writer's check for an empty host list.
    Private Shared Sub WithRegistrationLock(change As Action)
        Using gate As New Mutex(False, "Local\LTFSCopyGUI.ShellFolder.Registration")
            Try
                gate.WaitOne()
            Catch ex As AbandonedMutexException
                ' The previous Writer exited while holding the lock; this thread now owns it.
            End Try

            Try
                change()
            Finally
                gate.ReleaseMutex()
            End Try
        End Using
    End Sub

    ' IPC drops the process entry only when its last mount is gone. Ignore exited
    ' Writers even if no Explorer view was open to observe their exit.
    Private Shared Function HasLiveHost() As Boolean
        Using hosts = Microsoft.Win32.Registry.CurrentUser.OpenSubKey("Software\LTFSCopyGUI\ShellFolder\Hosts")
            If hosts Is Nothing Then Return False
            For Each key In hosts.GetValueNames()
                Dim pid As Integer
                If Not Integer.TryParse(key, pid) Then Continue For
                Try
                    Using writer = System.Diagnostics.Process.GetProcessById(pid)
                        Return True
                    End Using
                Catch ex As ArgumentException
                    ' Windows no longer has a process for this host ID.
                End Try
            Next
        End Using
        Return False
    End Function

    Public Sub New(owner As LTFSWriter, root As ltfsindex.directory, snapshot As LazySchemaStore)
        If Not IsSupported Then Throw New PlatformNotSupportedException()
        _owner = owner
        _index = owner.schema
        _canTransfer = owner.ShellTapeAvailable
        Dim store = DirectCast(root.LazyStoreReference, LazySchemaStore)

        ' The backing store may belong to the Writer or to this mount alone.
        Try
            ' The LTFS root names the volume even when it contains no files. The drive GUID
            ' identifies the mount, so two Writers can publish the same volume label.
            Dim label = _index._directory(0).name
            Dim volume = If(String.IsNullOrWhiteSpace(label), _index.volumeuuid.ToString(), label)
            Dim name = MountLabel(volume, _canTransfer, _index.volumeuuid)
            Dim directory = Encoding.UTF8.GetBytes(Application.StartupPath)
            Dim nativeStore = store.EnsureNativeStore()

            ' Explorer can enumerate as soon as the namespace is registered. Publish its
            ' children first and roll back this mount if registration fails.
            WithRegistrationLock(Sub()
                                     If ltsh_mount_ex(_drive, CUInt(_drive.Length), name, CUInt(name.Length), nativeStore, root.LazyRecordOffset, If(_canTransfer, 1UI, 0UI)) <> 0 Then Throw NativeFailure()
                                     _published = True
                                     If ltsh_register(directory, CUInt(directory.Length)) <> 0 Then Throw NativeFailure()
                                 End Sub)
            Serilog.Log.Information("Explorer mount published. Volume={Volume} Mount={Mount} Online={Online}",
                                    volume, Encoding.UTF8.GetString(_drive), _canTransfer)

            ' Command polling starts only after the volume has been published.
            AddHandler _owner.EnabledChanged, AddressOf EnabledChanged
            If _owner.ShellTransferBusy OrElse Not _owner.Enabled Then Block()
            AddHandler _timer.Tick, AddressOf PollCommands
            _timer.Start()
            _snapshot = snapshot
        Catch
            Dispose()
            Throw
        End Try
    End Sub

    ' Batch repeated writes to the same directory; Explorer only sees completed records.
    Private ReadOnly _dirty As New Dictionary(Of String, ltfsindex.directory)(StringComparer.Ordinal)
    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_refresh(drive As Byte(), driveLength As UInteger, entries As Byte(), size As UInteger) As Integer
    End Function

    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_paste_selection(buffer As Byte(), length As UInteger) As Integer
    End Function

    ' A Shell ticket represents the entire selection, even for mixed files and directories.
    Friend Function TryPasteSelection(target As ltfsindex.directory, source As String) As Boolean
        If _disposed <> 0 OrElse Not _canTransfer OrElse _owner.schema IsNot _index Then Return True
        Dim payload = Encoding.UTF8.GetBytes(String.Join(ChrW(0), Encoding.UTF8.GetString(_drive), DirectoryPath(target), source))
        Dim result = ltsh_paste_selection(payload, CUInt(payload.Length))
        If result < 0 Then _owner.PrintMsg(LTFSWriter.ShellText("ShellBusy"), IsWarn:=True)
        If result > 0 Then _owner.UpdateOperationControls()
        Return result <> 0
    End Function

    Private Shared Function DirectoryPath(folder As ltfsindex.directory) As String
        Dim ids As New Stack(Of Long)
        While folder.LazyParent IsNot Nothing
            ids.Push(folder.fileuid)
            folder = folder.LazyParent
        End While
        Return If(ids.Count = 0, String.Empty, "/" & String.Join("/", ids))
    End Function

    Friend Sub Changed(folder As ltfsindex.directory, Optional subtree As Boolean = False)
        If folder Is Nothing OrElse _disposed <> 0 Then Return
        SyncLock _dirty
            _dirty(DirectoryPath(folder)) = folder
            ' Newly created parents are absent from the native index too.
            Dim current = folder
            While current.LazyStoreReference Is Nothing AndAlso current.LazyParent IsNot Nothing
                current = current.LazyParent
                _dirty(DirectoryPath(current)) = current
            End While
        End SyncLock
        If Not subtree Then Return
        For Each child In folder.EnumerateLazyDirectories()
            Changed(child, True)
        Next
    End Sub

    Private Shared Sub AppendItem(buffer As StringBuilder, uid As Long, name As String, size As Long,
                                  modified As String, created As String, accessed As String)
        buffer.Append(uid).Append(ChrW(0)).Append(name).Append(ChrW(0))
        buffer.Append(size).Append(ChrW(0)).Append(modified).Append(ChrW(0))
        buffer.Append(created).Append(ChrW(0)).Append(accessed).Append(ChrW(0))
    End Sub

    ' A replaced file can have an empty hash list. Do not fall back to its old checksums.
    Private Shared Sub AppendHashes(buffer As StringBuilder, item As ltfsindex.file)
        If item.HasLazyRecord AndAlso item.MutationVersion = 0 Then Return
        buffer.Append("hashes").Append(ChrW(0))
        If item.extendedattributes IsNot Nothing Then
            For Each attr In item.extendedattributes
                If attr?.key Is Nothing OrElse Not attr.key.StartsWith("ltfs.hash.", StringComparison.OrdinalIgnoreCase) Then Continue For
                If String.IsNullOrWhiteSpace(attr.value) Then Continue For
                buffer.Append(attr.key).Append(ChrW(0)).Append(attr.value).Append(ChrW(0))
            Next
        End If
        buffer.Append(ChrW(0))
    End Sub

    ' Replace affected child lists without rebuilding extents, attributes or the entire tape.
    Friend Sub PublishChanges()
        SyncLock _dirty
            If _dirty.Count = 0 OrElse _disposed <> 0 OrElse _owner.schema IsNot _index Then Return
            Try
                For Each pair In _dirty
                    Dim buffer As New StringBuilder("LTS2")
                    buffer.Append(ChrW(0)).Append(pair.Key)
                    buffer.Append(ChrW(0))
                    For Each child In pair.Value.EnumerateLazyDirectories()
                        AppendItem(buffer, child.fileuid, child.name, -1, child.modifytime, child.creationtime, child.accesstime)
                    Next
                    For Each item In pair.Value.EnumerateLazyFiles()
                        AppendItem(buffer, item.fileuid, item.name, item.length, item.modifytime, item.creationtime, item.accesstime)
                        AppendHashes(buffer, item)
                    Next

                    Dim data = Encoding.UTF8.GetBytes(buffer.ToString())
                    If ltsh_refresh(_drive, CUInt(_drive.Length), data, CUInt(data.Length)) <> 0 Then Throw NativeFailure()
                Next
                _dirty.Clear()
            Catch ex As Exception
                _owner.PrintMsg(LTFSWriter.ShellText("ShellRefreshFailed", ex.Message), IsWarn:=True)
            End Try
        End SyncLock
    End Sub

    ' Close admission immediately; reopen only on an idle UI tick, never between scan and write.
    Private _blocked As Integer
    Private _finishCut As Action
    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_busy(drive As Byte(), length As UInteger, busy As UInteger) As Integer
    End Function

    <DllImport(NativeDll, CallingConvention:=CallingConvention.Winapi, ExactSpelling:=True)>
    Private Shared Function ltsh_handoff(drive As Byte(), length As UInteger, cancel As UInteger) As Integer
    End Function

    ' Query immediately for shortcuts and drops, including the interval before the next UI tick.
    Friend ReadOnly Property HasHandoff As Boolean
        Get
            If _disposed <> 0 OrElse Not _canTransfer Then Return False
            Return _finishCut IsNot Nothing OrElse ltsh_handoff(_drive, CUInt(_drive.Length), 0UI) <> 0
        End Get
    End Property

    Friend Function CancelHandoff() As Boolean
        If _disposed <> 0 OrElse Not _canTransfer Then Return False
        If _finishCut IsNot Nothing Then
            _finishCut = Nothing
            _owner.PrintMsg(LTFSWriter.ShellText("ShellDeleteCancelled"), IsWarn:=True)
        ElseIf _owner.WriterRunning OrElse ltsh_handoff(_drive, CUInt(_drive.Length), 1UI) <> 1 Then
            Return False
        End If
        _owner.UpdateOperationControls()
        Return True
    End Function

    Friend Sub Block()
        If _disposed <> 0 OrElse Not _canTransfer Then Return
        If Interlocked.Exchange(_blocked, 1) = 0 Then ltsh_busy(_drive, CUInt(_drive.Length), 1UI)
    End Sub

    Private Sub EnabledChanged(sender As Object, e As EventArgs)
        If Not _owner.Enabled Then Block()
    End Sub

    Private Sub PollCommands(sender As Object, e As EventArgs)
        If Volatile.Read(_disposed) <> 0 Then Return
        If _owner.schema IsNot _index OrElse (_canTransfer AndAlso Not _owner.ShellTapeAvailable) Then
            _owner.UnmountShell()
            Return
        End If
        If Not _canTransfer Then Return
        If _owner.WriterRunning OrElse Not _owner.Enabled Then
            Block()
            Return
        End If
        PublishChanges()

        ' The source deletion is the last step of the same move, not a new command.
        If _finishCut IsNot Nothing Then
            Dim finish = _finishCut
            _finishCut = Nothing
            Try
                finish()
            Catch ex As Exception
                _owner.PrintMsg(ex.Message, IsWarn:=True)
            Finally
                _owner.UpdateOperationControls()
            End Try
            Return
        End If

        If Interlocked.Exchange(_blocked, 0) <> 0 Then
            If ltsh_busy(_drive, CUInt(_drive.Length), 0UI) <> 0 Then
                Interlocked.Exchange(_blocked, 1)
                Return
            End If
        End If
        Dim written, operation As UInteger
        If ltsh_next_command(_drive, CUInt(_drive.Length), _buffer, CUInt(_buffer.Length), written, operation) <> 0 Then
            If written <= _buffer.Length OrElse written > 16 * 1024 * 1024 Then Return
            ReDim _buffer(CInt(written) - 1)
            If ltsh_next_command(_drive, CUInt(_drive.Length), _buffer, CUInt(_buffer.Length), written, operation) <> 0 Then Return
        End If
        If operation = 0 Then
            ' Disable menus while waiting, and restore them on release or expiry.
            _owner.UpdateOperationControls(onlyIfChanged:=True)
            Return
        End If
        Interlocked.Exchange(_blocked, 1)

        ' Keep one batch together, even while a dialog pumps messages.
        _timer.Stop()
        Try
            Dim fields = Encoding.UTF8.GetString(_buffer, 0, CInt(written)).Split(ChrW(0))
            Serilog.Log.Information("Explorer command received. Mount={Mount} Operation={Operation} Fields={Fields}",
                                    Encoding.UTF8.GetString(_drive), operation, fields.Length)
            RunTransfer(operation, fields)
        Catch ex As Exception
            Serilog.Log.Error(ex, "Explorer command failed. Operation={Operation}", operation)
            MessageBox.Show(_owner, ex.Message, "LTFSCopyGUI", MessageBoxButtons.OK, MessageBoxIcon.Error)
        Finally
            If _disposed = 0 Then
                _owner.UpdateOperationControls()
                _timer.Start()
            End If
        End Try
    End Sub

    Private Shared Function Resolve(index As ltfsindex, path As String, ByRef file As ltfsindex.file) As ltfsindex.directory
        If index Is Nothing OrElse index._directory.Count <> 1 Then Throw New IOException(LTFSWriter.ShellText("ShellNoIndex"))
        Dim directory = index._directory(0)
        Dim parts = If(path, String.Empty).Split({"/"c}, StringSplitOptions.RemoveEmptyEntries)
        For position = 0 To parts.Length - 1
            Dim uid = Long.Parse(parts(position), Globalization.CultureInfo.InvariantCulture)
            Dim child = directory.EnumerateLazyDirectories().FirstOrDefault(Function(item) item.fileuid = uid)
            If child IsNot Nothing Then
                directory = child
            ElseIf position = parts.Length - 1 Then
                file = directory.EnumerateLazyFiles().FirstOrDefault(Function(item) item.fileuid = uid)
                If file Is Nothing Then Throw New FileNotFoundException(LTFSWriter.ShellText("ShellEntryGone"))
            Else
                Throw New DirectoryNotFoundException()
            End If
        Next
        Return directory
    End Function

    ' Explorer selections are siblings. Resolve the parent once and scan each list once.
    Private Function SelectEntries(paths As String(), ByRef parent As ltfsindex.directory, Optional includeEmpty As Boolean = False) As LTFSWriter.ShellSelection
        Dim prefix = paths(0).Substring(0, paths(0).LastIndexOf("/"c) + 1)
        Dim ids As New HashSet(Of Long)
        For Each path In paths
            If prefix.Length = 0 OrElse Not path.StartsWith(prefix, StringComparison.Ordinal) Then Throw New InvalidDataException(LTFSWriter.ShellText("ShellInvalidSelection"))
            ids.Add(Long.Parse(path.Substring(prefix.Length), Globalization.CultureInfo.InvariantCulture))
        Next

        ' Reject a stale selection before starting any work.
        Dim leaf As ltfsindex.file = Nothing
        parent = Resolve(_index, prefix, leaf)
        If leaf IsNot Nothing Then Throw New DirectoryNotFoundException()
        Dim selected As New LTFSWriter.ShellSelection
        For Each folder In parent.EnumerateLazyDirectories()
            If ids.Remove(folder.fileuid) AndAlso (includeEmpty OrElse folder.TotalFiles > 0) Then selected.Folders.Add(folder)
            If ids.Count = 0 Then Return selected
        Next
        For Each item In parent.EnumerateLazyFiles()
            If ids.Remove(item.fileuid) Then selected.Files.Add(item)
            If ids.Count = 0 Then Return selected
        Next
        Throw New FileNotFoundException(LTFSWriter.ShellText("ShellSelectionGone"))
    End Function

    ' Reserve follows host, drive and target UID. Release it even for an empty selection.
    Private Sub DeliverTapeSelection(fields As String(), cut As Boolean)
        Dim delivered = False
        Try
            Dim paths = fields.Skip(4).ToArray()
            Dim parent As ltfsindex.directory = Nothing
            Dim selected = SelectEntries(paths, parent)
            If selected.Files.Count + selected.Folders.Count = 0 Then Return
            Dim committed As Action = If(cut, CutCallback(paths), Nothing)

            _owner.OfferDirectTapeCopy(selected, committed, Sub(offer)
                Dim payload = Encoding.UTF8.GetBytes(String.Join(ChrW(0), fields(0), fields(1), fields(3), fields(2), offer))
                If ltsh_drop_offer(payload, CUInt(payload.Length)) <> 0 Then Throw NativeFailure()
                delivered = True
            End Sub)
        Finally
            If Not delivered Then
                Dim release = Encoding.UTF8.GetBytes(String.Join(ChrW(0), fields(0), fields(1), fields(3)))
                ltsh_drop_offer(release, CUInt(release.Length))
            End If
        End Try
    End Sub

    Private Sub RunTransfer(operation As UInteger, fields As String())
        ' The Shell captures both the selected UIDs and the destination before enqueueing.
        Select Case operation
            Case 2UI, 6UI, 8UI, 10UI
                ImportSelection(operation, TargetFolder(fields(0)), fields)
                Return
            Case 7UI, 13UI
                DeliverTapeSelection(fields, operation = 13UI)
                Return
            Case 15UI, 16UI, 17UI
                ManageEntries(operation, fields)
                Return
            Case 11UI, 12UI
                SameTape(fields(0), fields.Skip(1).ToArray(), operation = 12UI)
                Return
        End Select

        Dim parent As ltfsindex.directory = Nothing
        Dim offset = If(operation = 9UI OrElse operation = 14UI, 1, 0)
        Dim paths = fields.Skip(offset).ToArray()
        Dim selected = SelectEntries(paths, parent)
        If selected.Files.Count + selected.Folders.Count = 0 Then Return
        Dim committed As Action = Nothing
        If operation = 14UI Then committed = CutCallback(paths)

        Select Case operation
            Case 1UI
                ExtractSelection(selected)
            Case 9UI, 14UI
                Dim destination = fields(0)
                If Not IO.Path.IsPathRooted(destination) OrElse Not IO.Directory.Exists(destination) Then Throw New DirectoryNotFoundException()
                _owner.ExportShellFiles(destination, selected, onCommitted:=committed)

        End Select
    End Sub

    Private Sub ImportSelection(operation As UInteger, directory As ltfsindex.directory, fields As String())
        Dim paths As String()
        Select Case operation
            Case 6UI, 10UI
                paths = fields.Skip(1).ToArray()
            Case 8UI
                _owner.TryBeginDirectTapePaste(directory, fields(1))
                Return
            Case Else
                Using dialog As New OpenFileDialog With {.Multiselect = True, .Title = LTFSWriter.ShellText("ShellImportTitle")}
                    If dialog.ShowDialog(_owner) <> DialogResult.OK Then Return
                    paths = dialog.FileNames
                End Using
        End Select

        ' A modal picker can outlive the original tape or mount.
        If _disposed = 0 AndAlso _owner.schema Is _index AndAlso _owner.ShellTapeAvailable AndAlso _owner.AllowOperation AndAlso paths.Length > 0 Then
            _owner.ImportTapePaths(directory, paths, operation = 10UI)
        End If
    End Sub

    Private Sub ExtractSelection(selected As LTFSWriter.ShellSelection)
        ' Preserve Save As for a single file, otherwise pick the output root once.
        If selected.Files.Count = 1 AndAlso selected.Folders.Count = 0 Then
            Using dialog As New SaveFileDialog With {.FileName = IO.Path.GetFileName(selected.Files(0).name), .OverwritePrompt = True}
                If dialog.ShowDialog(_owner) = DialogResult.OK AndAlso _owner.schema Is _index Then
                    _owner.ExportShellFiles(IO.Path.GetDirectoryName(dialog.FileName), selected, dialog.FileName)
                End If
            End Using
            Return
        End If

        Using dialog As New FolderBrowserDialog()
            If dialog.ShowDialog(_owner) = DialogResult.OK AndAlso _owner.schema Is _index Then _owner.ExportShellFiles(dialog.SelectedPath, selected)
        End Using
    End Sub

    ' The target callback may arrive while this Writer is busy or while the GUI is unlocking.
    Private Function CutCallback(paths As String()) As Action
        Dim generation = _index.generationnumber
        Return Sub()
                   If _owner.IsDisposed Then Return
                   ' Check cancellation before the worker can clear StopFlag and release its lock.
                   _owner.Invoke(New Action(Sub()
                       If _disposed <> 0 OrElse _owner.StopFlag Then
                           _owner.PrintMsg(LTFSWriter.ShellText("ShellClosed"), IsWarn:=True)
                           Return
                       End If
                       _finishCut = Sub() FinishCut(paths, generation)
                   End Sub))
               End Sub
    End Function

    ' All metadata-only edits share the normal device reservation and index commit path.
    Private Sub EditIndex(change As Action, undo As Action)
        If _disposed <> 0 OrElse _owner.schema IsNot _index OrElse Not _owner.ShellTapeAvailable OrElse _owner.ShellTransferBusy OrElse _owner.UnwrittenCount <> 0 Then
            Throw New IOException(LTFSWriter.ShellText("ShellNotEditable"))
        End If
        Dim generation = _index.generationnumber
        Dim previousUid = _index.highestfileuid
        Dim previousBytes = _owner.TotalBytesUnindexed
        Dim modified = _owner.Modified
        _owner.StopFlag = False
        _owner.LockGUI()
        Task.Run(Sub()
            Dim reserved, changed As Boolean
            Try
                If _disposed <> 0 OrElse _owner.schema IsNot _index OrElse Not _owner.ShellTapeAvailable Then Throw New IOException(LTFSWriter.ShellText("ShellTapeChanged"))
                TapeUtils.ReserveUnit(_owner.driveHandle)
                reserved = True
                TapeUtils.PreventMediaRemoval(_owner.driveHandle)
                If _owner.StopFlag Then Throw New OperationCanceledException()
                changed = True
                change()
                If _owner.StopFlag Then Throw New OperationCanceledException()
                _owner.TotalBytesUnindexed = Math.Max(1L, previousBytes)
                _owner.Modified = True
                _owner.CommitShellIndex()
            Catch ex As Exception
                ' Roll back only before the generation advances; a failed flush is ambiguous.
                If changed AndAlso generation = _index.generationnumber Then
                    undo()
                    _index.highestfileuid = previousUid
                    _owner.TotalBytesUnindexed = previousBytes
                    _owner.Modified = modified
                End If
                _owner.PrintMsg(LTFSWriter.ShellText("ShellNotCommitted", ex.Message), IsWarn:=True)
            Finally
                If reserved Then
                    Try
                        TapeUtils.AllowMediumRemoval(_owner.driveHandle)
                    Catch ex As Exception
                        _owner.PrintMsg(ex.Message, IsWarn:=True)
                    End Try
                    Try
                        TapeUtils.ReleaseUnit(_owner.driveHandle)
                    Catch ex As Exception
                        _owner.PrintMsg(ex.Message, IsWarn:=True)
                    End Try
                End If
                PublishChanges()
                _owner.LockGUI(False)
                _owner.RefreshDisplay()
            End Try
        End Sub)
    End Sub

    ' Explicit management commands may target empty directories, unlike a file transfer.
    Private Sub ManageEntries(operation As UInteger, fields As String())
        Dim parent As ltfsindex.directory = Nothing
        Dim selected As LTFSWriter.ShellSelection = Nothing
        If operation = 17UI Then
            parent = TargetFolder(fields(0))
        Else
            Dim paths = If(operation = 15UI, fields, {fields(0)})
            selected = SelectEntries(paths, parent, includeEmpty:=True)
        End If

        ' Ask once for the selected batch. A successful cut already has its own commit receipt.
        If operation = 15UI Then
            Dim count = selected.Files.Count + selected.Folders.Count
            If MessageBox.Show(_owner, LTFSWriter.ShellText("ShellDeletePrompt", count), LTFSWriter.ShellText("ShellCaption"),
                               MessageBoxButtons.OKCancel, MessageBoxIcon.Warning) <> DialogResult.OK Then Return
            RemoveSelection(parent, selected)
            Return
        End If

        Dim item = If(selected Is Nothing, Nothing, selected.Files.FirstOrDefault())
        Dim folder = If(selected Is Nothing, Nothing, selected.Folders.FirstOrDefault())
        Dim original As String = If(item?.name, folder?.name)
        Dim name = If(fields.Length > 1, fields(1), If(original, String.Empty))
        If fields.Length = 1 AndAlso DisplayHelper.ShowInputDialog(If(operation = 17UI, LTFSWriter.ShellText("ShellFolderName"), LTFSWriter.ShellText("ShellItemName")),
            If(operation = 17UI, LTFSWriter.ShellText("ShellNewfolder"), LTFSWriter.ShellText("ShellRename")), name) <> DialogResult.OK Then Return
        If String.Equals(original, name, StringComparison.Ordinal) Then Return
        If String.IsNullOrWhiteSpace(name) OrElse name.IndexOfAny(Path.GetInvalidFileNameChars()) >= 0 OrElse
            name.EndsWith(".") OrElse name.EndsWith(" ") OrElse parent.FindDirectoryByName(name) IsNot Nothing OrElse
            parent.FindFileByName(name) IsNot Nothing Then Throw New IOException(LTFSWriter.ShellText("ShellBadName", name))

        ' Only an explicit New Folder action creates an empty directory.
        If operation = 17UI Then
            Dim stamp = Date.UtcNow.ToString("yyyy-MM-ddTHH:mm:ss.fffffff00Z", Globalization.CultureInfo.InvariantCulture)
            folder = New ltfsindex.directory With {.name = name, .fileuid = _index.highestfileuid + 1,
                .creationtime = stamp, .changetime = stamp, .modifytime = stamp, .accesstime = stamp, .backuptime = stamp}
            EditIndex(Sub()
                          _index.highestfileuid += 1
                          parent.AddDirectory(folder)
                          Changed(parent)
                          Changed(folder)
                      End Sub, Sub() parent.RemoveDirectory(folder))
            Return
        End If

        Dim rename As Action(Of String) = Sub(value)
            If item IsNot Nothing Then
                item.name = value
            Else
                folder.name = value
            End If
            Changed(parent)
        End Sub
        EditIndex(Sub() rename(name), Sub() rename(original))
    End Sub

    Private Sub FinishCut(paths As String(), generation As ULong)
        If _index.generationnumber <> generation OrElse _owner.schema IsNot _index OrElse
            _owner.UnwrittenCount <> 0 OrElse _owner.TotalBytesUnindexed <> 0 Then
            Throw New IOException(LTFSWriter.ShellText("ShellSourceChanged"))
        End If
        Dim parent As ltfsindex.directory = Nothing
        Dim selected = SelectEntries(paths, parent)
        RemoveSelection(parent, selected, preserveEmpty:=True)
    End Sub

    Private Sub RemoveSelection(parent As ltfsindex.directory, selected As LTFSWriter.ShellSelection, Optional preserveEmpty As Boolean = False)
        Dim removed As New LTFSWriter.ShellSelection
        Dim undo As New Stack(Of Action)
        EditIndex(Sub()
                      If preserveEmpty Then
                          DetachForMove(parent, selected, removed, undo)
                      Else
                          Detach(parent, selected, removed)
                      End If
                      Changed(parent)
                  End Sub, Sub() RestoreMove(parent, removed, undo))
    End Sub

    Private Shared Sub Detach(parent As ltfsindex.directory, items As LTFSWriter.ShellSelection, removed As LTFSWriter.ShellSelection)
        For Each item In items.Files
            If Not parent.RemoveFile(item) Then Throw New IOException(item.name)
            removed.Files.Add(item)
        Next
        For Each folder In items.Folders
            If Not parent.RemoveDirectory(folder) Then Throw New IOException(folder.name)
            removed.Folders.Add(folder)
        Next
    End Sub

    Private Shared Sub Attach(parent As ltfsindex.directory, items As LTFSWriter.ShellSelection)
        parent.AddFiles(items.Files)
        parent.AddDirectories(items.Folders)
    End Sub

    ' Duplicate metadata only. GetCopy preserves xattrs and the physical extent addresses.
    Private Function CloneFile(item As ltfsindex.file) As ltfsindex.file
        If item.openforwrite Then Throw New IOException(item.name)
        _index.highestfileuid += 1
        Return item.GetCopy(_index.highestfileuid)
    End Function

    Private Function CloneTree(folder As ltfsindex.directory) As ltfsindex.directory
        Dim copy = LTFSWriter.CreateDirectoryDetailsEdit(folder)
        _index.highestfileuid += 1
        copy.fileuid = _index.highestfileuid
        For Each item In folder.EnumerateLazyFiles()
            copy.AddFile(CloneFile(item))
        Next
        For Each child In folder.EnumerateLazyDirectories()
            If child.TotalFiles > 0 Then copy.AddDirectory(CloneTree(child))
        Next
        Return copy
    End Function

    ' Keep untransferred empty branches at the source. Only shared ancestors need new UIDs.
    Private Function RetainEmptyBranches(folder As ltfsindex.directory, undo As Stack(Of Action)) As ltfsindex.directory
        Dim retained As ltfsindex.directory = Nothing
        For Each child In folder.EnumerateLazyDirectories().ToArray()
            If _owner.StopFlag Then Throw New OperationCanceledException()
            Dim branch As ltfsindex.directory
            If child.TotalFiles = 0 Then
                If Not folder.RemoveDirectory(child) Then Throw New IOException(child.name)
                undo.Push(Sub() folder.AddDirectory(child))
                branch = child
            Else
                branch = RetainEmptyBranches(child, undo)
                If branch Is Nothing Then Continue For
            End If

            ' The original folder and all its files keep their identity on a same-tape move.
            If retained Is Nothing Then
                retained = LTFSWriter.CreateDirectoryDetailsEdit(folder)
                _index.highestfileuid += 1
                retained.fileuid = _index.highestfileuid
            End If
            retained.AddDirectory(branch)
        Next
        Return retained
    End Function

    Private Sub DetachForMove(parent As ltfsindex.directory, items As LTFSWriter.ShellSelection,
                              removed As LTFSWriter.ShellSelection, undo As Stack(Of Action))
        Detach(parent, items, removed)
        For Each folder In removed.Folders
            Dim retained = RetainEmptyBranches(folder, undo)
            If retained Is Nothing Then Continue For
            parent.AddDirectory(retained)
            undo.Push(Sub() parent.RemoveDirectory(retained))
            Changed(retained, True)
        Next
    End Sub

    Private Shared Sub RestoreMove(parent As ltfsindex.directory, removed As LTFSWriter.ShellSelection, undo As Stack(Of Action))
        For Each restore In undo
            restore()
        Next
        Attach(parent, removed)
    End Sub

    Private Sub SameTape(destination As String, paths As String(), cut As Boolean)
        Dim parent As ltfsindex.directory = Nothing
        Dim items = SelectEntries(paths, parent)
        If items.Files.Count + items.Folders.Count = 0 Then Return
        Dim sameParent = paths(0).Substring(0, paths(0).LastIndexOf("/"c)) = destination
        If sameParent AndAlso cut Then Return
        If paths.Any(Function(p) destination = p OrElse destination.StartsWith(p & "/", StringComparison.Ordinal)) Then
            Throw New IOException(LTFSWriter.ShellText("ShellNested"))
        End If

        ' Validate the entire selection before detaching a single source item.
        Dim target = TargetFolder(destination)
        Dim names As New HashSet(Of String)(StringComparer.OrdinalIgnoreCase)
        Dim chooseName As Func(Of String, String) = Function(original)
            Dim candidate = original
            Dim ordinal = 1
            While names.Contains(candidate) OrElse target.FindDirectoryByName(candidate) IsNot Nothing OrElse target.FindFileByName(candidate) IsNot Nothing
                If Not sameParent Then Throw New IOException(LTFSWriter.ShellText("ShellExists", original))
                candidate = LTFSWriter.ShellText("ShellCopyName", IO.Path.GetFileNameWithoutExtension(original), ordinal, IO.Path.GetExtension(original))
                ordinal += 1
            End While
            names.Add(candidate)
            Return candidate
        End Function

        Dim added, removed As New LTFSWriter.ShellSelection
        Dim undo As New Stack(Of Action)
        Dim attaching = False
        Dim change As Action = Sub()
            For Each item In items.Files
                Dim name = chooseName(item.name)
                Dim entry = If(cut, item, CloneFile(item))
                If Not cut Then entry.name = name
                added.Files.Add(entry)
            Next

            For Each folder In items.Folders
                Dim name = chooseName(folder.name)
                Dim entry = If(cut, folder, CloneTree(folder))
                If Not cut Then entry.name = name
                added.Folders.Add(entry)
            Next
            If cut Then DetachForMove(parent, items, removed, undo)
            attaching = True
            Attach(target, added)
            Changed(parent)
            Changed(target)
            For Each copy In added.Folders
                Changed(copy, True)
            Next
        End Sub

        ' Detach only newly attached records when rolling back, never an existing namesake.
        EditIndex(change, Sub()
            If attaching Then target.RemoveFiles(added.Files)
            For Each child In added.Folders
                If attaching Then target.RemoveDirectory(child)
            Next
            RestoreMove(parent, removed, undo)
        End Sub)
    End Sub

    Private Function TargetFolder(path As String) As ltfsindex.directory
        Dim file As ltfsindex.file = Nothing
        Dim result = Resolve(_index, path, file)
        If file IsNot Nothing Then Throw New DirectoryNotFoundException()
        Return result
    End Function


    Public Sub Dispose() Implements IDisposable.Dispose
        If Interlocked.Exchange(_disposed, 1) <> 0 Then Return
        ' Stop command polling before releasing the native mount and its index view.
        RemoveHandler _owner.EnabledChanged, AddressOf EnabledChanged
        _timer.Dispose()
        Try
            If Not _published Then Return
            WithRegistrationLock(Sub()
                                     If ltsh_unmount(_drive, CUInt(_drive.Length)) <> 0 Then Throw NativeFailure()
                                     If Not HasLiveHost() AndAlso ltsh_unregister() <> 0 Then Throw NativeFailure()
                                 End Sub)
            Serilog.Log.Information("Explorer mount removed. Mount={Mount}", Encoding.UTF8.GetString(_drive))
        Catch ex As Exception
            Serilog.Log.Error(ex, "Failed to remove the Writer's Explorer mount.")
        Finally
            _snapshot?.AbortBuild()
        End Try
    End Sub
End Class
