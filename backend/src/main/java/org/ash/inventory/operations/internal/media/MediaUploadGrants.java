package org.ash.inventory.operations.internal.media;

import org.ash.inventory.blobs.api.BlobStore;
import org.ash.inventory.blobs.api.MediaTypes;
import org.ash.inventory.operations.internal.application.InventoryMediaService;
import org.ash.inventory.platform.api.ApiException;

import io.quarkus.narayana.jta.QuarkusTransaction;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import jakarta.transaction.Transactional;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.jboss.logging.Logger;

import java.io.FilterInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.security.SecureRandom;
import java.time.Duration;
import java.util.Base64;
import java.util.HexFormat;
import java.util.List;

/**
 * Upload grants for clients that cannot send multipart requests, such as MCP agents: a grant is an unguessable URL
 * secret, stored only as a hash, bound to the caller that requested it, valid for {@link #TTL} and spent by one upload.
 * The bytes are accepted exactly like {@link MediaService#upload}: sniffed, size-limited, quota-counted and staged.
 */
@ApplicationScoped
public class MediaUploadGrants {
    private static final Logger LOG = Logger.getLogger(MediaUploadGrants.class);
    public static final Duration TTL = Duration.ofMinutes(10);
    public static final List<String> CONTENT_TYPES = List.of("image/png", "image/jpeg", "image/webp");
    private static final int SECRET_BYTES = 32;
    /** Unpadded base64url encoding of {@link #SECRET_BYTES}. */
    private static final int SECRET_LENGTH = 43;

    /** An instance field, not static: a native image would otherwise freeze a build-time seed into the binary. */
    private final SecureRandom secureRandom = new SecureRandom();
    @Inject BlobStore blobs;
    @Inject InventoryMediaService registry;
    @ConfigProperty(name = "inventory.media.max-upload-bytes", defaultValue = "10485760") long maxUploadBytes;

    public static final int MAX_GRANTS_PER_CALL = 20;

    public record Request(String fileName, String contentType) {}
    public record Grant(String mediaKey, String secret, long expiresAt, long maxBytes) {}
    /** What the upload stored: the type is the sniffed one, never a client claim. */
    public record Received(String mediaKey, String contentType, long bytes) {}

    /** All or nothing: every grant is quota-checked in one transaction, so a rejected file leaves no grants behind. */
    @Transactional
    public List<Grant> issueAll(List<Request> requests) {
        if (requests == null || requests.isEmpty() || requests.size() > MAX_GRANTS_PER_CALL)
            throw ApiException.badRequest("Request 1 to " + MAX_GRANTS_PER_CALL + " uploads per call");
        var grants = new java.util.ArrayList<Grant>();
        for (int index = 0; index < requests.size(); index++) {
            var request = requests.get(index);
            try {
                grants.add(issue(request == null ? null : request.fileName(), request == null ? null : request.contentType()));
            } catch (ApiException rejected) {
                throw new ApiException(rejected.status, "files[" + index + "]: " + rejected.getMessage());
            }
        }
        return grants;
    }

    private Grant issue(String fileName, String contentType) {
        if (!CONTENT_TYPES.contains(contentType))
            throw new ApiException(415, "contentType must be image/png, image/jpeg or image/webp");
        // The key carries the declared type's extension, so the received bytes can be checked against it.
        String key = blobs.allocateKey(MediaTypes.fileName(fileName, contentType));
        byte[] random = new byte[SECRET_BYTES];
        secureRandom.nextBytes(random);
        String secret = Base64.getUrlEncoder().withoutPadding().encodeToString(random);
        long expiresAt = System.currentTimeMillis() + TTL.toMillis();
        registry.requestUpload(key, hash(secret), expiresAt);
        return new Grant(key, secret, expiresAt, maxUploadBytes);
    }

    /** Accepts the bytes of a granted upload. Runs outside any caller transaction, like {@link MediaService#upload}. */
    @Transactional(Transactional.TxType.NEVER)
    public Received receive(String secret, Long declaredBytes, InputStream body) {
        if (secret == null || secret.length() != SECRET_LENGTH) throw invalidGrant();
        if (declaredBytes != null && declaredBytes > maxUploadBytes) throw new ApiException(413, "The file is too large");
        // Spending the secret happens first and commits on its own: a second request with it finds nothing.
        String key = QuarkusTransaction.requiringNew().call(() -> registry.beginUpload(hash(secret), System.currentTimeMillis()));
        Path file = null;
        try {
            file = tempFile();
            long bytes;
            try (var bounded = new Bounded(body, maxUploadBytes)) {
                Files.copy(bounded, file, StandardCopyOption.REPLACE_EXISTING);
                bytes = bounded.read;
            } catch (IOException interrupted) {
                throw ApiException.badRequest("The upload was interrupted");
            }
            String contentType = MediaTypes.sniff(file);
            if (contentType == null || !contentType.equals(MediaTypes.fromKey(key)))
                throw new ApiException(415, "The bytes must be the PNG, JPEG or WebP image that the grant was requested for");
            blobs.put(key, contentType, file);
            QuarkusTransaction.requiringNew().run(() -> registry.completeUpload(key));
            return new Received(key, contentType, bytes);
        } catch (RuntimeException failure) {
            abandon(key);
            throw failure;
        } finally {
            if (file != null) try { Files.deleteIfExists(file); } catch (IOException ignored) { /* temp dir cleanup */ }
        }
    }

    private static Path tempFile() {
        try {
            return Files.createTempFile("media-upload-", ".tmp");
        } catch (IOException failure) {
            throw new ApiException(500, "Could not receive the upload");
        }
    }

    private void abandon(String key) {
        try { QuarkusTransaction.requiringNew().run(() -> registry.abandonUpload(key)); }
        catch (RuntimeException failure) { LOG.warn("Could not abandon a failed upload grant; the staged purge removes it", failure); }
    }

    private static ApiException invalidGrant() {
        return ApiException.notFound("Upload link is invalid, expired or already used");
    }

    static String hash(String secret) {
        try {
            return HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(secret.getBytes(StandardCharsets.UTF_8)));
        } catch (NoSuchAlgorithmException unavailable) {
            throw new IllegalStateException("SHA-256 is unavailable", unavailable);
        }
    }

    /** Stops reading the request body once it exceeds the limit, so an upload cannot grow the temp file without bound. */
    private static final class Bounded extends FilterInputStream {
        private final long limit;
        private long read;

        Bounded(InputStream body, long limit) {
            super(body);
            this.limit = limit;
        }

        @Override
        public int read() throws IOException {
            int value = super.read();
            if (value >= 0 && ++read > limit) throw tooLarge();
            return value;
        }

        @Override
        public int read(byte[] buffer, int offset, int length) throws IOException {
            int count = super.read(buffer, offset, length);
            if (count > 0 && (read += count) > limit) throw tooLarge();
            return count;
        }

        private static ApiException tooLarge() {
            return new ApiException(413, "The file is too large");
        }
    }
}
