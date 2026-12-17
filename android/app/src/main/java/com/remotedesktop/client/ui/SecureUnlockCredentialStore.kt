package com.remotedesktop.client.ui

import android.content.Context
import android.content.SharedPreferences
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.nio.charset.StandardCharsets
import java.security.KeyStore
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
 * - Uses a fresh random 12-byte GCM IV per write and stores ciphertext strictly in private app
 *   preferences (`MODE_PRIVATE`); credentials are NEVER uploaded to any relay/cloud server and
 *   NEVER written to logs.
 * - Falls back gracefully to an ephemeral in-memory map ONLY when `AndroidKeyStore` is absent
 *   (e.g. JVM Robolectric unit tests).
 */
class SecureUnlockCredentialStore(context: Context) {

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
            if (testMemoryFallback.containsKey(norm)) return true
            return !prefs.getString(ENTRY_PREFIX + norm, null).isNullOrBlank()
        }
    }

    fun saveCredential(hostKey: String, credential: String): Boolean {
        val norm = normalizeHostKey(hostKey) ?: return false
        if (credential.isEmpty() || credential.length > 128) return false
        synchronized(this) {
            val key = getOrCreateSecretKey()
            if (key == null) {
                testMemoryFallback[norm] = credential
                return true
            }
            return runCatching {
                val cipher = Cipher.getInstance(TRANSFORMATION)
                cipher.init(Cipher.ENCRYPT_MODE, key)
                val iv = cipher.iv
                val encrypted = cipher.doFinal(credential.toByteArray(StandardCharsets.UTF_8))
                val blob = ByteArray(iv.size + encrypted.size)
                System.arraycopy(iv, 0, blob, 0, iv.size)
                System.arraycopy(encrypted, 0, blob, iv.size, encrypted.size)
                val encoded = Base64.encodeToString(blob, Base64.NO_WRAP)
                prefs.edit().putString(ENTRY_PREFIX + norm, encoded).apply()
                true
            }.getOrDefault(false)
        }
    }

    fun loadCredential(hostKey: String): String? {
        val norm = normalizeHostKey(hostKey) ?: return null
        synchronized(this) {
            testMemoryFallback[norm]?.let { return it }
            val encoded = prefs.getString(ENTRY_PREFIX + norm, null) ?: return null
            val key = getOrCreateSecretKey() ?: return null
            return runCatching {
                val blob = Base64.decode(encoded, Base64.NO_WRAP)
                if (blob.size <= GCM_IV_LEN) return@runCatching null
                val iv = blob.copyOfRange(0, GCM_IV_LEN)
                val ciphertext = blob.copyOfRange(GCM_IV_LEN, blob.size)
                val cipher = Cipher.getInstance(TRANSFORMATION)
                cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(GCM_TAG_BITS, iv))
                val plainBytes = cipher.doFinal(ciphertext)
                try {
                    String(plainBytes, StandardCharsets.UTF_8)
                } finally {
                    plainBytes.fill(0)
                }
            }.getOrNull()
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
        val diskCount = prefs.all.keys.count { it.startsWith(ENTRY_PREFIX) }
        maxOf(diskCount, testMemoryFallback.size)
    }

    private fun normalizeHostKey(raw: String): String? {
        val clean = raw.trim()
        return clean.ifEmpty { null }
    }

    private fun getOrCreateSecretKey(): SecretKey? {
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
