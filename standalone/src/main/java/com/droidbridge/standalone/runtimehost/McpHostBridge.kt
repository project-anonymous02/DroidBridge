package com.droidbridge.standalone.runtimehost

import android.os.ParcelFileDescriptor
import com.droidbridge.standalone.execution.android.AndroidExecutionException
import kotlinx.coroutines.CancellationException
import org.json.JSONObject
import java.io.Closeable
import java.util.concurrent.atomic.AtomicReference

internal const val MCP_ARTIFACT_ROLE = "mcp_artifact"
internal const val ARTIFACT_QUERY_TIMEOUT_MILLIS = 30_000L

internal class McpScreenReadReply(
    val payload: ByteArray,
    val descriptor: ParcelFileDescriptor,
) : Closeable {
    override fun close() = descriptor.close()
}

/** One S-MCP-006 artifact query answer; a `read` carries its one read-only descriptor. */
internal class McpArtifactQueryReply(
    val payload: ByteArray,
    val descriptor: ParcelFileDescriptor?,
) : Closeable {
    override fun close() {
        descriptor?.close()
    }
}

/**
 * The native MCP listener's only way into the Runtime. Every tool call and artifact query goes
 * through [RuntimeHostController], so the facade never selects a host itself (S-MCP-005/006).
 * A failure this host can name is answered with the Runtime envelope that names it, so the caller
 * reads its code and reason; only an envelope that cannot be read at all returns null, which the
 * facade answers as `-32603`.
 */
internal object McpHostBridge {
    private val host = AtomicReference<RuntimeHostController?>(null)
    private val screenReader = AtomicReference<((String) -> McpScreenReadReply)?>(null)

    fun install(controller: RuntimeHostController) {
        host.set(controller)
    }

    fun installScreenReader(reader: (String) -> McpScreenReadReply) {
        screenReader.set(reader)
    }

    @JvmStatic
    fun readScreen(screen: String, descriptor: IntArray): ByteArray? {
        return try {
            require(descriptor.size == 1 && descriptor[0] == -1)
            val reader = screenReader.get()
                ?: throw AndroidExecutionException(
                    "CAPABILITY_UNAVAILABLE",
                    "screen reader is not installed in this Runtime process",
                )
            reader(screen).use { reply ->
                descriptor[0] = reply.descriptor.detachFd()
                reply.payload
            }
        } catch (failure: CancellationException) {
            throw failure
        } catch (failure: Exception) {
            if (descriptor.size == 1) descriptor[0] = -1
            val execution = failure as? AndroidExecutionException
            val code = execution?.code ?: when (failure) {
                is SecurityException -> "PERMISSION_DENIED"
                is IllegalArgumentException -> "INVALID_ARGUMENT"
                else -> "IO_ERROR"
            }
            val reason = execution?.reason ?: failure.message ?: "screen read failed without a reason"
            JSONObject()
                .put("_mcp_read_error", JSONObject().put("code", code).put("reason", reason))
                .toString()
                .encodeToByteArray()
        }
    }

    @JvmStatic
    fun submit(envelope: ByteArray): ByteArray? {
        val requestId = submissionRequestId(envelope) ?: return null
        val controller = host.get()
            ?: return runtimeFailureEnvelope(
                requestId,
                ErrorToken.CapabilityUnavailable.wire,
                "no Runtime host is installed in this process",
            )
        return runCatching { controller.submit(envelope) }.getOrElse { failure ->
            runtimeFailureEnvelope(
                requestId,
                runtimeFailureCode(failure),
                runtimeFailureMessage(failure),
            )
        }
    }

    @JvmStatic
    fun queryArtifacts(query: ByteArray, descriptor: IntArray): ByteArray? {
        return try {
            require(descriptor.size == 1 && descriptor[0] == -1)
            val controller = host.get()
                ?: throw AndroidExecutionException(
                    "CAPABILITY_UNAVAILABLE",
                    "no Runtime host is installed in this process",
                )
            controller.queryArtifacts(query).use { reply ->
                // Detach only after the query and descriptor have both been validated.
                descriptor[0] = reply.descriptor?.detachFd() ?: -1
                reply.payload
            }
        } catch (failure: CancellationException) {
            throw failure
        } catch (failure: Exception) {
            if (descriptor.size == 1) descriptor[0] = -1
            val execution = failure as? AndroidExecutionException
            val code = execution?.code ?: (failure as? RuntimeStartException)?.code
                ?: when (failure) {
                    is SecurityException -> "PERMISSION_DENIED"
                    is IllegalArgumentException -> "INVALID_ARGUMENT"
                    else -> "IO_ERROR"
                }
            val reason = execution?.reason
                ?: failure.message
                ?: "artifact query failed without a reason"
            JSONObject()
                .put("_mcp_artifact_error", JSONObject().put("code", code).put("reason", reason))
                .toString()
                .encodeToByteArray()
        }
    }
}
