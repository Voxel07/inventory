package org.ash.inventory.operations.adapter.mcp;

import org.ash.inventory.blobs.api.MediaTypes;
import org.ash.inventory.operations.internal.contract.ApiModels;
import org.ash.inventory.operations.internal.media.MediaService;
import org.ash.inventory.platform.api.ApiException;

import jakarta.enterprise.context.ApplicationScoped;
import jakarta.inject.Inject;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Base64;
import java.util.List;
import java.util.function.Function;
import java.util.function.Supplier;
import org.eclipse.microprofile.config.inject.ConfigProperty;

/**
 * Inline item images for MCP clients, which cannot call the multipart media endpoint. Uploads are staged exactly like
 * {@code POST /api/media} (outside any transaction, per-user quota) and then attached by the item command itself.
 */
@ApplicationScoped
class McpImageUploads {
    private static final int MAX_ITEM_IMAGES = 8;

    @Inject MediaService media;
    @ConfigProperty(name = "inventory.media.max-upload-bytes", defaultValue = "10485760") long maxUploadBytes;

    /**
     * Appends the uploads to the item's images and saves it. Without explicit {@code images} the item keeps its
     * current ones. Staged uploads are removed again when the command fails.
     */
    <T> T save(List<InventoryMcpDtos.ImageUpload> uploads, ApiModels.ItemInput input,
            Supplier<List<String>> currentImages, Function<ApiModels.ItemInput, T> command) {
        if (uploads == null || uploads.isEmpty() || input == null) return command.apply(input);
        var images = new ArrayList<>(input.images() != null ? input.images() : currentImages.get());
        if (images.size() + uploads.size() > MAX_ITEM_IMAGES)
            throw ApiException.badRequest("An item can have at most " + MAX_ITEM_IMAGES + " images");
        var staged = stage(uploads);
        images.addAll(staged);
        try {
            return command.apply(input.withImages(images));
        } catch (RuntimeException failure) {
            discard(staged);
            throw failure;
        }
    }

    private List<String> stage(List<InventoryMcpDtos.ImageUpload> uploads) {
        var keys = new ArrayList<String>();
        try {
            for (int index = 0; index < uploads.size(); index++) keys.add(stage("imageUploads[" + index + "]: ", uploads.get(index)));
            return keys;
        } catch (RuntimeException failure) {
            discard(keys);
            throw failure;
        }
    }

    private String stage(String field, InventoryMcpDtos.ImageUpload upload) {
        String encoded = upload == null || upload.contentBase64() == null ? "" : upload.contentBase64().strip();
        // Accept data URLs as well as bare base64; the declared type is ignored either way.
        if (encoded.startsWith("data:")) encoded = encoded.substring(encoded.indexOf(',') + 1);
        encoded = encoded.replaceAll("\\s", "");
        if (encoded.isEmpty()) throw ApiException.badRequest(field + "contentBase64 is required");
        if ((long) encoded.length() / 4 * 3 > maxUploadBytes + 2) throw new ApiException(413, field + "The file is too large");
        byte[] bytes;
        try { bytes = Base64.getDecoder().decode(encoded); }
        catch (IllegalArgumentException invalid) { throw ApiException.badRequest(field + "contentBase64 is not valid base64"); }
        if (bytes.length > maxUploadBytes) throw new ApiException(413, field + "The file is too large");
        String contentType = MediaTypes.sniff(bytes);
        if (!MediaTypes.isImage(contentType))
            throw new ApiException(415, field + "Only WebP, PNG and JPEG images can be attached to items");
        Path file = null;
        try {
            file = Files.createTempFile("mcp-image-", MediaTypes.EXTENSIONS.get(contentType));
            Files.write(file, bytes);
            return media.upload(MediaTypes.fileName(upload.fileName(), contentType), contentType, file).key();
        } catch (IOException failure) {
            throw new ApiException(500, field + "Could not stage the image");
        } finally {
            if (file != null) try { Files.deleteIfExists(file); } catch (IOException ignored) { /* temp dir cleanup */ }
        }
    }

    /** Best effort: whatever stays behind is removed by the staged-upload purge. */
    private void discard(List<String> keys) {
        for (var key : keys) {
            try { media.deleteStaged(key); } catch (RuntimeException ignored) { /* purge job */ }
        }
    }
}
