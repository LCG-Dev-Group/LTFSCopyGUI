Imports Microsoft.Win32.SafeHandles
Imports System.ComponentModel
Imports System.Diagnostics
Imports System.IO
Imports System.Runtime.InteropServices
Imports System.Text
Imports System.Threading

Friend NotInheritable Class DirectTapeCopyNative
    Friend Const BridgeAbiVersion As UInteger = 1UI
    Friend Const ResultOk As Integer = 0
    Friend Const ResultTimeout As Integer = 1
    Friend Const ResultDone As Integer = 2
    Friend Const ResultBufferTooSmall As Integer = 3
    Friend Const ResultCancelled As Integer = -3
    Friend Const FlagEof As Integer = 1

    <Flags>
    Friend Enum HashFlags As UInteger
        SHA1 = 1UI << 0
        SHA256 = 1UI << 1
        SHA512 = 1UI << 2
        MD5 = 1UI << 3
        CRC32 = 1UI << 4
        BLAKE3 = 1UI << 5
        XxHash3 = 1UI << 6
        XxHash128 = 1UI << 7
    End Enum

    <StructLayout(LayoutKind.Sequential)>
    Friend Structure BridgeConfig
        Public StructSize As UInteger
        Public AbiVersion As UInteger
        Public SlotSize As UInteger
        Public Reserved As UInteger
        Public CapacityBytes As ULong
        Public HashMask As UInteger
        Public Reserved2 As UInteger
    End Structure

    <StructLayout(LayoutKind.Sequential)>
    Friend Structure NativeSlot
        Public Token As ULong
        Public FileIndex As Long
        Public FileOffset As ULong
        Public Data As IntPtr
        Public Length As UInteger
        Public Flags As UInteger
    End Structure

    <StructLayout(LayoutKind.Sequential)>
    Friend Structure NativeTapeExtent
        Public FileOffset As ULong
        Public ByteCount As ULong
        Public StartBlock As ULong
        Public ByteOffset As UInteger
        Public Partition As Byte
        <MarshalAs(UnmanagedType.ByValArray, SizeConst:=3)>
        Public Reserved As Byte()
    End Structure

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function TapeRetryCallback(userData As IntPtr,
                                                message As IntPtr,
                                                messageLength As UInteger,
                                                partition As Byte,
                                                block As ULong) As Integer

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_abi_versionFn() As UInteger
    Friend Shared ReadOnly lfr_bridge_abi_version As lfr_bridge_abi_versionFn = OxideLibrary.Bind(Of lfr_bridge_abi_versionFn)(NameOf(lfr_bridge_abi_version))

    <UnmanagedFunctionPointer(CallingConvention.Winapi, CharSet:=CharSet.Unicode)>
    Friend Delegate Function lfr_bridge_create_consumerFn(name As String,
                                                       nameLength As UInteger,
                                                       ByRef config As BridgeConfig,
                                                       ByRef output As IntPtr) As Integer
    Friend Shared ReadOnly lfr_bridge_create_consumer As lfr_bridge_create_consumerFn = OxideLibrary.Bind(Of lfr_bridge_create_consumerFn)(NameOf(lfr_bridge_create_consumer))

    <UnmanagedFunctionPointer(CallingConvention.Winapi, CharSet:=CharSet.Unicode)>
    Friend Delegate Function lfr_bridge_open_producerFn(name As String,
                                                     nameLength As UInteger,
                                                     ByRef output As IntPtr) As Integer
    Friend Shared ReadOnly lfr_bridge_open_producer As lfr_bridge_open_producerFn = OxideLibrary.Bind(Of lfr_bridge_open_producerFn)(NameOf(lfr_bridge_open_producer))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_buffered_bytesFn(context As IntPtr) As ULong
    Friend Shared ReadOnly lfr_bridge_buffered_bytes As lfr_bridge_buffered_bytesFn = OxideLibrary.Bind(Of lfr_bridge_buffered_bytesFn)(NameOf(lfr_bridge_buffered_bytes))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_buffer_capacityFn(context As IntPtr) As ULong
    Friend Shared ReadOnly lfr_bridge_buffer_capacity As lfr_bridge_buffer_capacityFn = OxideLibrary.Bind(Of lfr_bridge_buffer_capacityFn)(NameOf(lfr_bridge_buffer_capacity))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_occupied_slotsFn(context As IntPtr) As ULong
    Friend Shared ReadOnly lfr_bridge_occupied_slots As lfr_bridge_occupied_slotsFn = OxideLibrary.Bind(Of lfr_bridge_occupied_slotsFn)(NameOf(lfr_bridge_occupied_slots))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_get_statsFn(context As IntPtr,
                                                 ByRef output As RustFastReaderProvider.PerformanceStats) As Integer
    Friend Shared ReadOnly lfr_bridge_get_stats As lfr_bridge_get_statsFn = OxideLibrary.Bind(Of lfr_bridge_get_statsFn)(NameOf(lfr_bridge_get_stats))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_wait_until_bufferedFn(context As IntPtr,
                                                           target As ULong,
                                                           timeoutMilliseconds As UInteger) As Integer
    Friend Shared ReadOnly lfr_bridge_wait_until_buffered As lfr_bridge_wait_until_bufferedFn = OxideLibrary.Bind(Of lfr_bridge_wait_until_bufferedFn)(NameOf(lfr_bridge_wait_until_buffered))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_acquire_slotFn(context As IntPtr,
                                                    expectedFileIndex As Long,
                                                    timeoutMilliseconds As UInteger,
                                                    ByRef output As NativeSlot) As Integer
    Friend Shared ReadOnly lfr_bridge_acquire_slot As lfr_bridge_acquire_slotFn = OxideLibrary.Bind(Of lfr_bridge_acquire_slotFn)(NameOf(lfr_bridge_acquire_slot))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_release_slotFn(context As IntPtr, token As ULong) As Integer
    Friend Shared ReadOnly lfr_bridge_release_slot As lfr_bridge_release_slotFn = OxideLibrary.Bind(Of lfr_bridge_release_slotFn)(NameOf(lfr_bridge_release_slot))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_get_file_hashesFn(context As IntPtr,
                                                       fileIndex As Long,
                                                       <Out> buffer As Byte(),
                                                       capacity As UInteger,
                                                       ByRef written As UInteger) As Integer
    Friend Shared ReadOnly lfr_bridge_get_file_hashes As lfr_bridge_get_file_hashesFn = OxideLibrary.Bind(Of lfr_bridge_get_file_hashesFn)(NameOf(lfr_bridge_get_file_hashes))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_last_errorFn(context As IntPtr,
                                                  <Out> buffer As Byte(),
                                                  capacity As UInteger,
                                                  ByRef written As UInteger) As Integer
    Friend Shared ReadOnly lfr_bridge_last_error As lfr_bridge_last_errorFn = OxideLibrary.Bind(Of lfr_bridge_last_errorFn)(NameOf(lfr_bridge_last_error))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_cancelFn(context As IntPtr) As Integer
    Friend Shared ReadOnly lfr_bridge_cancel As lfr_bridge_cancelFn = OxideLibrary.Bind(Of lfr_bridge_cancelFn)(NameOf(lfr_bridge_cancel))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_producer_completeFn(context As IntPtr) As Integer
    Friend Shared ReadOnly lfr_bridge_producer_complete As lfr_bridge_producer_completeFn = OxideLibrary.Bind(Of lfr_bridge_producer_completeFn)(NameOf(lfr_bridge_producer_complete))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_stream_tape_fileFn(context As IntPtr,
                                                        tapeHandle As IntPtr,
                                                        fileIndex As Long,
                                                        fileLength As ULong,
                                                        sourceBlockSize As UInteger,
                                                        <[In]> extents As NativeTapeExtent(),
                                                        extentCount As UInteger,
                                                        timeoutSeconds As UInteger,
                                                        automaticRetries As UInteger,
                                                        retryCallback As TapeRetryCallback,
                                                        userData As IntPtr) As Integer
    Friend Shared ReadOnly lfr_bridge_stream_tape_file As lfr_bridge_stream_tape_fileFn = OxideLibrary.Bind(Of lfr_bridge_stream_tape_fileFn)(NameOf(lfr_bridge_stream_tape_file))

    ' The callback is synchronous and belongs to this source image only.
    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function ImageReadCallback(partition As Byte, block As ULong, buffer As IntPtr, capacity As UInteger) As Integer

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Function lfr_bridge_stream_image_fileFn(context As IntPtr, read As ImageReadCallback,
                                                         fileIndex As Long, fileLength As ULong, sourceBlockSize As UInteger,
                                                         <[In]> extents As NativeTapeExtent(), extentCount As UInteger,
                                                         retryCallback As TapeRetryCallback) As Integer
    Friend Shared ReadOnly lfr_bridge_stream_image_file As lfr_bridge_stream_image_fileFn = OxideLibrary.Bind(Of lfr_bridge_stream_image_fileFn)(NameOf(lfr_bridge_stream_image_file))

    <UnmanagedFunctionPointer(CallingConvention.Winapi)>
    Friend Delegate Sub lfr_bridge_destroyFn(context As IntPtr)
    Friend Shared ReadOnly lfr_bridge_destroy As lfr_bridge_destroyFn = OxideLibrary.Bind(Of lfr_bridge_destroyFn)(NameOf(lfr_bridge_destroy))

    Friend Shared Function ParseHashes(text As String) As Dictionary(Of String, String)
        Dim result As New Dictionary(Of String, String)(StringComparer.OrdinalIgnoreCase)
        If String.IsNullOrEmpty(text) Then Return result
        For Each part As String In text.Split({vbTab}, StringSplitOptions.RemoveEmptyEntries)
            Dim pair = part.Split(New Char() {"="c}, 2)
            If pair.Length = 2 Then result(pair(0)) = pair(1)
        Next
        Return result
    End Function

    Friend Shared Function ReadText(context As IntPtr,
                                    callNative As Func(Of Byte(), UInteger, TextResult)) As TextResult
        Dim buffer(2047) As Byte
        Dim result = callNative(buffer, CUInt(buffer.Length))
        If result.Code = ResultBufferTooSmall Then
            ReDim buffer(CInt(result.Written))
            result = callNative(buffer, CUInt(buffer.Length))
        End If
        If result.Code = ResultOk Then result.Text = Encoding.UTF8.GetString(buffer, 0, CInt(result.Written))
        Return result
    End Function

    Friend Structure TextResult
        Public Code As Integer
        Public Written As UInteger
        Public Text As String
    End Structure

    Friend Shared Function LastError(context As IntPtr) As String
        Dim result = ReadText(context,
                              Function(buffer, capacity)
                                  Dim written As UInteger
                                  Dim code = lfr_bridge_last_error(context, buffer, capacity, written)
                                  Return New TextResult With {.Code = code, .Written = written}
                              End Function)
        Return If(result.Text, String.Empty)
    End Function

    Friend Shared Sub ThrowResult(context As IntPtr, result As Integer, operation As String)
        If result = ResultOk Then Return
        If result = ResultCancelled Then Throw New OperationCanceledException($"Direct tape copy cancelled during {operation}")
        Dim message = If(context = IntPtr.Zero, String.Empty, LastError(context))
        If String.IsNullOrEmpty(message) Then message = $"Direct tape copy {operation} failed ({result})"
        Throw New IOException(message)
    End Sub

    Friend Shared Function ReadPerformanceStats(context As IntPtr) As RustFastReaderProvider.PerformanceStats
        Dim result As New RustFastReaderProvider.PerformanceStats With {
            .StructSize = CUInt(Marshal.SizeOf(GetType(RustFastReaderProvider.PerformanceStats)))}
        ThrowResult(context, lfr_bridge_get_stats(context, result), "read bridge statistics")
        Return result
    End Function

    Friend Shared Function BuildHashMask(files As IEnumerable(Of DirectTapeCopyFile)) As UInteger
        Dim result As HashFlags = 0
        If My.Settings.LTFSWriter_ChecksumEnabled_SHA1 Then result = result Or HashFlags.SHA1
        If My.Settings.LTFSWriter_ChecksumEnabled_SHA256 Then result = result Or HashFlags.SHA256
        If My.Settings.LTFSWriter_ChecksumEnabled_SHA512 Then result = result Or HashFlags.SHA512
        If My.Settings.LTFSWriter_ChecksumEnabled_MD5 Then result = result Or HashFlags.MD5
        If My.Settings.LTFSWriter_ChecksumEnabled_CRC32 Then result = result Or HashFlags.CRC32
        If My.Settings.LTFSWriter_ChecksumEnabled_BLAKE3 Then result = result Or HashFlags.BLAKE3
        If My.Settings.LTFSWriter_ChecksumEnabled_XxHash3 Then result = result Or HashFlags.XxHash3
        If My.Settings.LTFSWriter_ChecksumEnabled_XxHash128 Then result = result Or HashFlags.XxHash128
        If files IsNot Nothing Then
            For Each file In files
                If file Is Nothing OrElse file.Xattrs Is Nothing Then Continue For
                For Each value In file.Xattrs
                    Select Case value.Key
                        Case ltfsindex.file.xattr.HashType.SHA1 : result = result Or HashFlags.SHA1
                        Case ltfsindex.file.xattr.HashType.SHA256 : result = result Or HashFlags.SHA256
                        Case ltfsindex.file.xattr.HashType.SHA512 : result = result Or HashFlags.SHA512
                        Case ltfsindex.file.xattr.HashType.MD5 : result = result Or HashFlags.MD5
                        Case ltfsindex.file.xattr.HashType.CRC32 : result = result Or HashFlags.CRC32
                        Case ltfsindex.file.xattr.HashType.BLAKE3 : result = result Or HashFlags.BLAKE3
                        Case ltfsindex.file.xattr.HashType.XxHash3 : result = result Or HashFlags.XxHash3
                        Case ltfsindex.file.xattr.HashType.XxHash128 : result = result Or HashFlags.XxHash128
                    End Select
                Next
            Next
        End If
        Return CUInt(result)
    End Function
End Class

Public NotInheritable Class DirectTapeCopyBridgeConsumer
    Implements IDisposable, IFastReaderConsumer

    Private _context As IntPtr
    Private ReadOnly _capacity As Long
    Private _remaining As Long
    ' Serialize UI polling and remote cancellation with native context destruction.
    ' Slot reads/writes and disposal remain owned by the writer thread.
    Private ReadOnly _lifetimeLock As New Object()
    Private _disposed As Integer
    Private _peerError As String

    Public Sub New(name As String, blockSize As Integer, capacityBytes As Long, hashMask As UInteger, remainingBytes As Long)
        If String.IsNullOrWhiteSpace(name) Then Throw New ArgumentNullException(NameOf(name))
        If blockSize <= 0 Then Throw New ArgumentOutOfRangeException(NameOf(blockSize))
        capacityBytes = (capacityBytes \ blockSize) * blockSize
        If capacityBytes < CLng(blockSize) * 2L Then Throw New ArgumentOutOfRangeException(NameOf(capacityBytes), "Direct-copy buffer requires at least two tape blocks")
        _capacity = capacityBytes
        _remaining = remainingBytes
        Try
            Dim config As New DirectTapeCopyNative.BridgeConfig With {
                .StructSize = CUInt(Marshal.SizeOf(GetType(DirectTapeCopyNative.BridgeConfig))),
                .AbiVersion = DirectTapeCopyNative.BridgeAbiVersion,
                .SlotSize = CUInt(blockSize),
                .CapacityBytes = CULng(capacityBytes),
                .HashMask = hashMask}
            Dim result = DirectTapeCopyNative.lfr_bridge_create_consumer(name, CUInt(name.Length), config, _context)
            DirectTapeCopyNative.ThrowResult(_context, result, "create shared-memory consumer")
            If _context = IntPtr.Zero Then Throw New IOException("Native direct-copy bridge returned a null consumer")
        Catch
            Dispose()
            Throw
        End Try
    End Sub

    Public ReadOnly Property BufferedBytes As Long Implements IFastReaderConsumer.BufferedBytes
        Get
            SyncLock _lifetimeLock
                Return If(_context = IntPtr.Zero, 0L, CLng(DirectTapeCopyNative.lfr_bridge_buffered_bytes(_context)))
            End SyncLock
        End Get
    End Property

    Public ReadOnly Property BufferCapacityBytes As Long Implements IFastReaderConsumer.BufferCapacityBytes
        Get
            Return If(_context = IntPtr.Zero, _capacity, CLng(DirectTapeCopyNative.lfr_bridge_buffer_capacity(_context)))
        End Get
    End Property

    Public ReadOnly Property OccupiedSlotCount As ULong Implements IFastReaderConsumer.OccupiedSlotCount
        Get
            Return If(_context = IntPtr.Zero, 0UL, DirectTapeCopyNative.lfr_bridge_occupied_slots(_context))
        End Get
    End Property

    Public ReadOnly Property RemainingBytes As Long Implements IFastReaderConsumer.RemainingBytes
        Get
            Return Math.Max(0L, Interlocked.Read(_remaining))
        End Get
    End Property

    Public Function ReadSlot(expectedFileIndex As Long, cancellationToken As CancellationToken) As RustFastReaderProvider.Slot Implements IFastReaderConsumer.ReadSlot
        ThrowIfDisposed()
        While True
            cancellationToken.ThrowIfCancellationRequested()
            Dim native As DirectTapeCopyNative.NativeSlot
            Dim result = DirectTapeCopyNative.lfr_bridge_acquire_slot(_context, expectedFileIndex, 100UI, native)
            If result = DirectTapeCopyNative.ResultOk Then
                Return New RustFastReaderProvider.Slot With {
                    .Token = native.Token,
                    .FileIndex = native.FileIndex,
                    .FileOffset = CLng(native.FileOffset),
                    .DataPtr = native.Data,
                    .Length = CInt(native.Length),
                    .Flags = CInt(native.Flags)}
            End If
            If result = DirectTapeCopyNative.ResultTimeout Then Continue While
            If result = DirectTapeCopyNative.ResultDone Then Throw New EndOfStreamException($"Direct tape source completed before file {expectedFileIndex} EOF")
            If result = DirectTapeCopyNative.ResultCancelled AndAlso Not String.IsNullOrEmpty(_peerError) Then Throw New IOException(_peerError)
            DirectTapeCopyNative.ThrowResult(_context, result, $"acquire file {expectedFileIndex} slot")
        End While
    End Function

    Public Sub AdvanceSlot(slot As RustFastReaderProvider.Slot) Implements IFastReaderConsumer.AdvanceSlot
        ThrowIfDisposed()
        DirectTapeCopyNative.ThrowResult(_context,
                                         DirectTapeCopyNative.lfr_bridge_release_slot(_context, slot.Token),
                                         "release shared-memory slot")
        If slot.Length > 0 Then Interlocked.Add(_remaining, -CLng(slot.Length))
    End Sub

    Public Function GetPerformanceStats() As RustFastReaderProvider.PerformanceStats Implements IFastReaderConsumer.GetPerformanceStats
        ThrowIfDisposed()
        Return DirectTapeCopyNative.ReadPerformanceStats(_context)
    End Function

    Public Sub WaitForStreamFillFraction(fraction As Double, cancellationToken As CancellationToken) Implements IFastReaderConsumer.WaitForStreamFillFraction
        ThrowIfDisposed()
        Dim bounded = Math.Max(0.0, Math.Min(1.0, fraction))
        While True
            cancellationToken.ThrowIfCancellationRequested()
            Dim target = Math.Min(CLng(Math.Ceiling(BufferCapacityBytes * bounded)), RemainingBytes)
            If target <= 0 OrElse BufferedBytes >= target Then Return
            Dim result = DirectTapeCopyNative.lfr_bridge_wait_until_buffered(_context, CULng(target), 100UI)
            If result = DirectTapeCopyNative.ResultOk OrElse result = DirectTapeCopyNative.ResultDone Then Return
            If result = DirectTapeCopyNative.ResultTimeout Then Continue While
            If result = DirectTapeCopyNative.ResultCancelled AndAlso Not String.IsNullOrEmpty(_peerError) Then Throw New IOException(_peerError)
            DirectTapeCopyNative.ThrowResult(_context, result, "wait for bridge buffer fill")
        End While
    End Sub

    Public Function GetCompletedFileHashes(fileIndex As Long) As Dictionary(Of String, String) Implements IFastReaderConsumer.GetCompletedFileHashes
        ThrowIfDisposed()
        Dim result = DirectTapeCopyNative.ReadText(_context,
                                                    Function(buffer, capacity)
                                                        Dim written As UInteger
                                                        Dim code = DirectTapeCopyNative.lfr_bridge_get_file_hashes(_context, fileIndex, buffer, capacity, written)
                                                        Return New DirectTapeCopyNative.TextResult With {.Code = code, .Written = written}
                                                    End Function)
        DirectTapeCopyNative.ThrowResult(_context, result.Code, $"get file {fileIndex} hashes")
        Return DirectTapeCopyNative.ParseHashes(result.Text)
    End Function

    Public Sub Cancel() Implements IFastReaderConsumer.Cancel
        SyncLock _lifetimeLock
            CancelCore()
        End SyncLock
    End Sub

    Private Sub CancelCore()
        If _context <> IntPtr.Zero Then DirectTapeCopyNative.lfr_bridge_cancel(_context)
    End Sub

    Public Sub SetPeerError(message As String)
        _peerError = If(message, "Direct tape-copy source failed")
        Cancel()
    End Sub

    Private Sub ThrowIfDisposed()
        If Volatile.Read(_disposed) <> 0 OrElse _context = IntPtr.Zero Then Throw New ObjectDisposedException(NameOf(DirectTapeCopyBridgeConsumer))
    End Sub

    Public Sub Dispose() Implements IDisposable.Dispose
        SyncLock _lifetimeLock
            DisposeCore()
        End SyncLock
    End Sub

    Private Sub DisposeCore()
        If Interlocked.Exchange(_disposed, 1) <> 0 Then Return
        If _context <> IntPtr.Zero Then
            DirectTapeCopyNative.lfr_bridge_cancel(_context)
            DirectTapeCopyNative.lfr_bridge_destroy(_context)
            _context = IntPtr.Zero
        End If
    End Sub
End Class

Public NotInheritable Class DirectTapeCopyBridgeProducer
    Implements IDisposable

    Private _context As IntPtr
    Private _disposed As Integer
    Private _retryDelegate As DirectTapeCopyNative.TapeRetryCallback

    Public Sub New(name As String)
        Try
            Dim result = DirectTapeCopyNative.lfr_bridge_open_producer(name, CUInt(name.Length), _context)
            DirectTapeCopyNative.ThrowResult(_context, result, "open shared-memory producer")
        Catch
            Dispose()
            Throw
        End Try
    End Sub

    Public Sub StreamFile(tapeHandle As IntPtr,
                          file As DirectTapeCopyFile,
                          sourceBlockSize As Integer,
                          retryPrompt As Func(Of String, Boolean),
                          cancellationToken As CancellationToken)
        If file Is Nothing Then Throw New ArgumentNullException(NameOf(file))
        cancellationToken.ThrowIfCancellationRequested()
        Dim extents = file.Extents.OrderBy(Function(value) value.FileOffset).
            Select(Function(value) New DirectTapeCopyNative.NativeTapeExtent With {
                .FileOffset = CULng(value.FileOffset),
                .ByteCount = CULng(value.ByteCount),
                .StartBlock = CULng(value.StartBlock),
                .ByteOffset = CUInt(value.ByteOffset),
                .Partition = CByte(value.Partition),
                .Reserved = New Byte(2) {}}).ToArray()
        _retryDelegate = Function(userData, message, messageLength, partition, block)
                             If cancellationToken.IsCancellationRequested Then Return 0
                             Dim text = Marshal.PtrToStringAnsi(message, CInt(messageLength))
                             Return If(retryPrompt IsNot Nothing AndAlso retryPrompt(text), 1, 0)
                         End Function
        Dim before = DirectTapeCopyNative.ReadPerformanceStats(_context)
        Dim timer = Stopwatch.StartNew()
        ' An image mapping is local to this Writer. Only physical handles go to SCSI.
        Dim result As Integer
        If TapeUtils.DriverTypeSetting = TapeUtils.DriverType.TapeStream Then
            Dim image As TapeImage = Nothing
            If Not TapeStreamMapping.MappingTable.TryGetValue(tapeHandle, image) Then Throw New IOException(LTFSWriter.ShellText("ShellTapeChanged"))
            result = DirectTapeCopyNative.lfr_bridge_stream_image_file(
                _context, AddressOf image.ReadDirectCopyBlock, file.Ordinal, CULng(file.Length),
                CUInt(sourceBlockSize), extents, CUInt(extents.Length), _retryDelegate)
        Else
            ' Keep the original LTO producer and retry policy.
            result = DirectTapeCopyNative.lfr_bridge_stream_tape_file(
                _context, tapeHandle, file.Ordinal, CULng(file.Length), CUInt(sourceBlockSize),
                extents, CUInt(extents.Length), 1800UI, 3UI, _retryDelegate, IntPtr.Zero)
        End If
        GC.KeepAlive(_retryDelegate)
        timer.Stop()
        Dim after = DirectTapeCopyNative.ReadPerformanceStats(_context)
        Serilog.Log.Information("Direct tape source file completed. FileIndex={FileIndex} FileName={FileName} Result={Result} ElapsedMilliseconds={ElapsedMilliseconds} ScsiMilliseconds={ScsiMilliseconds} HashMilliseconds={HashMilliseconds} BufferWaitMilliseconds={BufferWaitMilliseconds}.",
                                file.Ordinal, file.RelativePath, result, timer.Elapsed.TotalMilliseconds,
                                (after.ReadWaitNanoseconds - before.ReadWaitNanoseconds) / 1000000.0,
                                (after.HashNanoseconds - before.HashNanoseconds) / 1000000.0,
                                (after.PublishWaitNanoseconds - before.PublishWaitNanoseconds) / 1000000.0)
        DirectTapeCopyNative.ThrowResult(_context, result, $"stream source file {file.RelativePath}")
    End Sub

    Public Sub Complete()
        DirectTapeCopyNative.ThrowResult(_context,
                                         DirectTapeCopyNative.lfr_bridge_producer_complete(_context),
                                         "complete source producer")
    End Sub

    Public Sub Cancel()
        If _context <> IntPtr.Zero Then DirectTapeCopyNative.lfr_bridge_cancel(_context)
    End Sub

    Public Sub Dispose() Implements IDisposable.Dispose
        If Interlocked.Exchange(_disposed, 1) <> 0 Then Return
        If _context <> IntPtr.Zero Then
            DirectTapeCopyNative.lfr_bridge_destroy(_context)
            _context = IntPtr.Zero
        End If
    End Sub
End Class
