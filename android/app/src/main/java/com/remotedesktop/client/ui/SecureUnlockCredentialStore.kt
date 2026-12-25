package com.remotedesktop.client.ui

import android.content.Context
import android.content.SharedPreferences
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.util.Base64
import java.nio.charset.StandardCharsets
import java.security.KeyStore
import java.security.Security
import java.security.UnrecoverableKeyException
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Hardware-backed local-only credential store for Windows Lock Screen one-tap unlock.
 *
 * Security invariants:
 * - Encrypts each saved Windows password/PIN with a non-exportable 256-bit `AES/GCM/NoPadding`
 *   key stored inside `AndroidKeyStore` (hardware TEE/StrongBox on real Android devices).
 * - Uses a fresh random 12-byte GCM IV per write, binds ciphertext to `hostKey` via GCM AAD,
 *   zeroes plaintext byte buffers immediately after use, and stores ciphertext strictly in private
 *   app preferences (`MODE_PRIVATE`); credentials are NEVER uploaded or logged.
 * - Uses an ephemeral in-memory map ONLY when the `AndroidKeyStore` security provider is absent
 *   (e.g. JVM Robolectric unit tests); real Keystore errors fail closed (`false` / `null`) and
 *   prune undecryptable entries.
 */
class SecureUnlockCredentialStore internal constructor(
    context: Context,
    private val keyProviderOverride: (() -> SecretKey?)? = null,
    private val allowMemoryFallback: Boolean = Security.getProvider(KEYSTORE_PROVIDER) == null,
) {
    constructor(context: Context) : this(
        context = context,
        keyProviderOverride = null,
        allowMemoryFallback = Security.getProvider(KEYSTORE_PROVIDER) == null,
    )

    companion object {
        private const val PREFS_NAME = "relay_desktop_unlock_vault"
        private const val KEY_ALIAS = "relay_desktop_unlock_aes256_v1"
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val GCM_TAG_BITS = 128
        private const val GCM_IV_LEN = 12
        private const val ENTRY_PREFIX = "cred_v1_"
    }

    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    private val testMemoryFallback = LinkedHashMap<String, String>()

    fun hasCredential(hostKey: String): Boolean {
        val norm = normalizeHostKey(hostKey) ?: return false
        synchronized(this) {
            if (allowMemoryFallback && testMemoryFallback.containsKey(norm)) return true
            val encoded = prefs.getString(ENTRY_PREFIX + norm, null) ?: return false
            if (encoded.isBlank()) {
                prefs.edit().remove(ENTRY_PREFIX + norm).apply()
                return false
            }
            val key = getOrCreateSecretKey() ?: return false
            return decryptBytes(norm, encoded, key)?.let { plain ->
                plain.fill(0)
                true
            } ?: false
        }
    }

    fun saveCredential(hostKey: String, credential: String): Boolean {
        val norm = normalizeHostKey(hostKey) ?: return false
        if (credential.isEmpty() || credential.length > 128) return false
        synchronized(this) {
            val key = getOrCreateSecretKey()
            if (key == null) {
                if (!allowMemoryFallback) {
                    return false
                }
                prefs.edit().remove(ENTRY_PREFIX + norm).apply()
                testMemoryFallback[norm] = credential
                return true
            }
            val plainBytes = credential.toByteArray(StandardCharsets.UTF_8)
            val aadBytes = norm.toByteArray(StandardCharsets.UTF_8)
            return try {
                val cipher = Cipher.getInstance(TRANSFORMATION)
                cipher.init(Cipher.ENCRYPT_MODE, key)
                cipher.updateAAD(aadBytes)
                val iv = cipher.iv
                val encrypted = cipher.doFinal(plainBytes)
                val blob = ByteArray(iv.size + encrypted.size)
                try {
                    System.arraycopy(iv, 0, blob, 0, iv.size)
                    System.arraycopy(encrypted, 0, blob, iv.size, encrypted.size)
                    val encoded = Base64.encodeToString(blob, Base64.NO_WRAP)
                    testMemoryFallback.remove(norm)
                    prefs.edit().putString(ENTRY_PREFIX + norm, encoded).apply()
                } finally {
                    encrypted.fill(0)
                    blob.fill(0)
                }
                true
            } catch (_: Throwable) {
                false
            } finally {
                plainBytes.fill(0)
                aadBytes.fill(0)
            }
        }
    }

    fun loadCredential(hostKey: String): String? {
        val norm = normalizeHostKey(hostKey) ?: return null
        synchronized(this) {
            if (allowMemoryFallback) {
                testMemoryFallback[norm]?.let { return it }
            }
            val encoded = prefs.getString(ENTRY_PREFIX + norm, null) ?: return null
            val key = getOrCreateSecretKey() ?: return null
            val plainBytes = decryptBytes(norm, encoded, key) ?: return null
            return try {
                String(plainBytes, StandardCharsets.UTF_8)
            } finally {
                plainBytes.fill(0)
            }
        }
    }

    fun clearCredential(hostKey: String) {
        val norm = normalizeHostKey(hostKey) ?: return
        synchronized(this) {
            testMemoryFallback.remove(norm)
            prefs.edit().remove(ENTRY_PREFIX + norm).apply()
        }
    }

    fun clearAll() {
        synchronized(this) {
            testMemoryFallback.clear()
            prefs.edit().clear().apply()
        }
    }

    fun savedHostCount(): Int = synchronized(this) {
        val validHosts = LinkedHashSet<String>()
        if (allowMemoryFallback) {
            validHosts.addAll(testMemoryFallback.keys)
        }
        val diskEntries = prefs.all.entries
            .filter { it.key.startsWith(ENTRY_PREFIX) }
            .mapNotNull { (k, v) ->
                val hostKey = k.removePrefix(ENTRY_PREFIX)
                val encoded = v as? String
                if (hostKey.isEmpty() || encoded.isNullOrBlank()) {
                    prefs.edit().remove(k).apply()
                    null
                } else {
                    hostKey to encoded
                }
            }
        if (diskEntries.isNotEmpty()) {
            val key = getOrCreateSecretKey()
            if (key != null) {
                for ((hostKey, encoded) in diskEntries) {
                    val plain = decryptBytes(hostKey, encoded, key)
                    if (plain != null) {
                        plain.fill(0)
                        validHosts.add(hostKey)
                    }
                }
            }
        }
        validHosts.size
    }

    private fun decryptBytes(hostKey: String, encoded: String, key: SecretKey): ByteArray? {
        val aadBytes = hostKey.toByteArray(StandardCharsets.UTF_8)
        return try {
            val blob = Base64.decode(encoded, Base64.NO_WRAP)
            if (blob.size <= GCM_IV_LEN) {
                pruneEntry(hostKey)
                return null
            }
            val iv = blob.copyOfRange(0, GCM_IV_LEN)
            val ciphertext = blob.copyOfRange(GCM_IV_LEN, blob.size)
            try {
                val cipher = Cipher.getInstance(TRANSFORMATION)
                cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(GCM_TAG_BITS, iv))
                cipher.updateAAD(aadBytes)
                cipher.doFinal(ciphertext)
            } finally {
                blob.fill(0)
                iv.fill(0)
                ciphertext.fill(0)
            }
        } catch (_: AEADBadTagException) {
            pruneEntry(hostKey)
            null
        } catch (_: UnrecoverableKeyException) {
            pruneEntry(hostKey)
            null
        } catch (_: KeyPermanentlyInvalidatedException) {
            pruneEntry(hostKey)
            null
        } catch (_: IllegalArgumentException) {
            pruneEntry(hostKey)
            null
        } catch (_: Throwable) {
            null
        } finally {
            aadBytes.fill(0)
        }
    }

    private fun pruneEntry(hostKey: String) {
        prefs.edit().remove(ENTRY_PREFIX + hostKey).apply()
    }

    private fun normalizeHostKey(raw: String): String? {
        val clean = raw.trim()
        return clean.ifEmpty { null }
    }

    private fun getOrCreateSecretKey(): SecretKey? {
        keyProviderOverride?.let { return runCatching { it() }.getOrNull() }
        if (Security.getProvider(KEYSTORE_PROVIDER) == null) return null
        return runCatching {
            val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
            val existing = ks.getKey(KEY_ALIAS, null) as? SecretKey
            if (existing != null) return@runCatching existing
            val keyGen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE_PROVIDER)
            keyGen.init(
                KeyGenParameterSpec.Builder(
                    KEY_ALIAS,
                    KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
                )
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build(),
            )
            keyGen.generateKey()
        }.getOrNull()
    }
}
