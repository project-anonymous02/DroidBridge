package com.droidbridge.standalone.execution.android

import java.io.Closeable
import java.io.IOException
import java.util.concurrent.atomic.AtomicBoolean
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class InMemoryImageTransportTest {
    @Test
    fun acceptsNormalPayloadAndDefaultTimeout() {
        InMemoryImageTransport.validate(1, InMemoryImageTransport.DEFAULT_TIMEOUT_MILLIS)
        InMemoryImageTransport.validate(InMemoryImageTransport.MAX_IMAGE_BYTES, 1)
    }

    @Test
    fun rejectsEmptyAndOversizedPayloads() {
        assertThrows(IllegalArgumentException::class.java) { InMemoryImageTransport.validate(0, 100) }
        assertThrows(IllegalArgumentException::class.java) {
            InMemoryImageTransport.validate(InMemoryImageTransport.MAX_IMAGE_BYTES + 1, 100)
        }
    }

    @Test
    fun rejectsInvalidTimeouts() {
        assertThrows(IllegalArgumentException::class.java) { InMemoryImageTransport.validate(1, 0) }
        assertThrows(IllegalArgumentException::class.java) { InMemoryImageTransport.validate(1, 60_001) }
    }

    @Test
    fun producerTransfersIdenticalBytesAcrossPartialWrites() {
        val source = ByteArray(32_777) { (it % 251).toByte() }
        val sink = RecordingSink(maxWrite = 137)
        InMemoryImageTransport.writeBounded(source, 1_000, AtomicBoolean(false), sink)
        assertArrayEquals(source, sink.bytes.toByteArray())
    }

    @Test
    fun consumerCloseIsReportedAsProducerFailure() {
        val sink = RecordingSink(maxWrite = 8).apply { closeReader = true }
        assertThrows(IOException::class.java) {
            InMemoryImageTransport.writeBounded(byteArrayOf(1, 2, 3), 1_000, AtomicBoolean(false), sink)
        }
    }

    @Test
    fun cancellationStopsProducerBeforeNextWrite() {
        val cancelled = AtomicBoolean(false)
        val sink = object : PipeSink {
            override fun awaitWritable(timeoutMillis: Int): Boolean {
                cancelled.set(true)
                return true
            }
            override fun write(bytes: ByteArray, offset: Int, length: Int): Int = error("must not write")
        }
        assertThrows(IOException::class.java) {
            InMemoryImageTransport.writeBounded(byteArrayOf(1), 1_000, cancelled, sink)
        }
    }

    @Test
    fun producerFailurePropagates() {
        val sink = object : PipeSink {
            override fun awaitWritable(timeoutMillis: Int) = true
            override fun write(bytes: ByteArray, offset: Int, length: Int): Int = throw IOException("injected")
        }
        assertThrows(IOException::class.java) {
            InMemoryImageTransport.writeBounded(byteArrayOf(1), 1_000, AtomicBoolean(false), sink)
        }
    }

    @Test
    fun timeoutStopsAnUnwritableProducer() {
        val sink = object : PipeSink {
            override fun awaitWritable(timeoutMillis: Int) = false
            override fun write(bytes: ByteArray, offset: Int, length: Int): Int = error("must not write")
        }
        var now = 0L
        assertThrows(IOException::class.java) {
            InMemoryImageTransport.writeBounded(
                byteArrayOf(1), 1, AtomicBoolean(false), sink,
            ) { now.also { now += 400_000 } }
        }
    }

    @Test
    fun descriptorOwnershipClosesExactlyOnce() {
        val descriptor = CountingCloseable()
        val ownership = DescriptorOwnership(descriptor)
        ownership.close()
        ownership.close()
        assertEquals(1, descriptor.closeCount)
        assertThrows(IllegalStateException::class.java) { ownership.take() }
    }

    @Test
    fun descriptorOwnershipTransfersWithoutClosing() {
        val descriptor = CountingCloseable()
        val ownership = DescriptorOwnership(descriptor)
        assertTrue(ownership.take() === descriptor)
        ownership.close()
        assertEquals(0, descriptor.closeCount)
        descriptor.close()
        assertEquals(1, descriptor.closeCount)
        assertThrows(IllegalStateException::class.java) { ownership.take() }
    }

    private class RecordingSink(private val maxWrite: Int) : PipeSink {
        val bytes = java.io.ByteArrayOutputStream()
        var closeReader = false

        override fun awaitWritable(timeoutMillis: Int): Boolean {
            if (closeReader) throw IOException("reader closed")
            return true
        }

        override fun write(bytes: ByteArray, offset: Int, length: Int): Int {
            if (closeReader) throw IOException("reader closed")
            val count = minOf(length, maxWrite)
            this.bytes.write(bytes, offset, count)
            return count
        }
    }

    private class CountingCloseable : Closeable {
        var closeCount = 0
            private set
        override fun close() { closeCount++ }
    }
}
