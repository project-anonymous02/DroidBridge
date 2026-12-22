package com.droidbridge.standalone.execution.android

import android.os.ParcelFileDescriptor
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import java.io.Closeable
import java.io.FileDescriptor
import java.io.IOException
import java.util.concurrent.CompletableFuture
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadFactory
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * One-shot, bounded, RAM-only image transport. The returned read descriptor can be placed in a
 * RoleDescriptor by a future integration; this helper does not invoke JNI or Rust itself.
 *
 * The caller must not mutate [image] until [TransportLease.completion] completes. The lease owns
 * the read endpoint until [TransportLease.takeReadDescriptor] transfers it to the caller. The
 * producer exclusively owns and closes the write endpoint.
 */
internal object InMemoryImageTransport {
    const val MAX_IMAGE_BYTES: Int = 8 * 1024 * 1024
    const val DEFAULT_TIMEOUT_MILLIS: Long = 10_000L
    private const val POLL_INTERVAL_MILLIS = 50
    private const val MAX_CONCURRENT_WRITERS = 2

    private val writers = ThreadPoolExecutor(
        MAX_CONCURRENT_WRITERS,
        MAX_CONCURRENT_WRITERS,
        0L,
        TimeUnit.MILLISECONDS,
        SynchronousQueue(),
        ThreadFactory { runnable ->
            Thread(runnable, "droidbridge-image-pipe").apply { isDaemon = true }
        },
        ThreadPoolExecutor.AbortPolicy(),
    )

    @Throws(IOException::class)
    fun create(
        image: ByteArray,
        timeoutMillis: Long = DEFAULT_TIMEOUT_MILLIS,
    ): TransportLease {
        validate(image.size, timeoutMillis)
        val (reader, writer) = ParcelFileDescriptor.createPipe()
        val cancelled = AtomicBoolean(false)
        val completion = CompletableFuture<Unit>()
        val lease = TransportLease(reader, cancelled, completion)

        try {
            val flags = Os.fcntlInt(writer.fileDescriptor, OsConstants.F_GETFL, 0)
            Os.fcntlInt(
                writer.fileDescriptor,
                OsConstants.F_SETFL,
                flags or OsConstants.O_NONBLOCK,
            )
            writers.execute {
                try {
                    writeBounded(
                        bytes = image,
                        timeoutMillis = timeoutMillis,
                        cancelled = cancelled,
                        sink = AndroidPipeSink(writer.fileDescriptor),
                    )
                    completion.complete(Unit)
                } catch (failure: Throwable) {
                    runCatching { lease.cancel() }
                    completion.completeExceptionally(failure)
                } finally {
                    closeQuietly(writer)
                }
            }
        } catch (failure: Throwable) {
            cancelled.set(true)
            closeQuietly(writer)
            runCatching { lease.close() }
            if (failure is RejectedExecutionException) {
                throw IOException("Image transport is busy", failure)
            }
            if (failure is Error) throw failure
            if (failure is IOException) throw failure
            throw IOException("Unable to start image transport", failure)
        }
        return lease
    }

    internal fun validate(size: Int, timeoutMillis: Long) {
        require(size in 1..MAX_IMAGE_BYTES) {
            "Image payload must contain 1..$MAX_IMAGE_BYTES bytes"
        }
        require(timeoutMillis in 1..60_000L) { "Timeout must be between 1 and 60000 ms" }
    }

    internal fun writeBounded(
        bytes: ByteArray,
        timeoutMillis: Long,
        cancelled: AtomicBoolean,
        sink: PipeSink,
        nanoTime: () -> Long = System::nanoTime,
    ) {
        val deadline = nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMillis)
        var offset = 0
        while (offset < bytes.size) {
            if (cancelled.get()) throw IOException("Image transport cancelled")
            val remainingNanos = deadline - nanoTime()
            if (remainingNanos <= 0L) throw IOException("Image transport timed out")
            val waitMillis = minOf(
                POLL_INTERVAL_MILLIS.toLong(),
                maxOf(1L, TimeUnit.NANOSECONDS.toMillis(remainingNanos)),
            ).toInt()
            if (!sink.awaitWritable(waitMillis)) continue
            if (cancelled.get()) throw IOException("Image transport cancelled")
            val written = sink.write(bytes, offset, bytes.size - offset)
            if (written < 0 || written > bytes.size - offset) {
                throw IOException("Image pipe returned an invalid write count")
            }
            if (written == 0) continue
            offset += written
        }
    }

    private fun closeQuietly(closeable: Closeable) {
        try {
            closeable.close()
        } catch (_: IOException) {
            // Ownership is relinquished even if the platform reports a close failure.
        }
    }
}

/** Minimal seam keeps the bounded producer loop testable without mocking Android framework APIs. */
internal interface PipeSink {
    @Throws(IOException::class)
    fun awaitWritable(timeoutMillis: Int): Boolean

    @Throws(IOException::class)
    fun write(bytes: ByteArray, offset: Int, length: Int): Int
}

private class AndroidPipeSink(private val fd: FileDescriptor) : PipeSink {
    private val pollFd = StructPollfd().apply {
        this.fd = this@AndroidPipeSink.fd
        events = OsConstants.POLLOUT.toShort()
    }
    private val pollArray = arrayOf(pollFd)

    override fun awaitWritable(timeoutMillis: Int): Boolean {
        try {
            pollFd.revents = 0
            val ready = Os.poll(pollArray, timeoutMillis)
            if (ready == 0) return false
            val events = pollFd.revents.toInt()
            if (events and (OsConstants.POLLERR or OsConstants.POLLHUP or OsConstants.POLLNVAL) != 0) {
                throw IOException("Image pipe reader closed")
            }
            return events and OsConstants.POLLOUT != 0
        } catch (failure: ErrnoException) {
            if (failure.errno == OsConstants.EINTR) return false
            throw IOException("Image pipe poll failed", failure)
        }
    }

    override fun write(bytes: ByteArray, offset: Int, length: Int): Int {
        try {
            return Os.write(fd, bytes, offset, length)
        } catch (failure: ErrnoException) {
            when (failure.errno) {
                OsConstants.EINTR, OsConstants.EAGAIN -> return 0
                OsConstants.EPIPE -> throw IOException("Image pipe reader closed", failure)
                else -> throw IOException("Image pipe write failed", failure)
            }
        }
    }
}

/** Owns the read endpoint until [takeReadDescriptor] transfers it to the caller. */
internal class TransportLease internal constructor(
    readDescriptor: ParcelFileDescriptor,
    private val cancelled: AtomicBoolean,
    val completion: CompletableFuture<Unit>,
) : Closeable {
    private val stateLock = Any()
    private val readOwnership = DescriptorOwnership(readDescriptor)

    fun takeReadDescriptor(): ParcelFileDescriptor = synchronized(stateLock) {
        check(!cancelled.get()) { "Image transport is cancelled" }
        readOwnership.take()
    }

    /** Stops the producer. A transferred descriptor remains the receiver's responsibility. */
    fun cancel() = synchronized(stateLock) {
        cancelled.set(true)
        readOwnership.close()
    }

    override fun close() = cancel()
}

/** Thread-safe, exactly-once close or ownership transfer for a single closeable resource. */
internal class DescriptorOwnership<T : Closeable>(descriptor: T) : Closeable {
    private val lock = Any()
    private var owned: T? = descriptor

    fun take(): T = synchronized(lock) {
        checkNotNull(owned) { "Descriptor ownership was already transferred or closed" }
            .also { owned = null }
    }

    override fun close() {
        val descriptor = synchronized(lock) { owned.also { owned = null } }
        descriptor?.close()
    }
}
