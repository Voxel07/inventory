package org.ash.inventory.operations.adapter.rest;

import com.fasterxml.jackson.core.JsonProcessingException;
import com.fasterxml.jackson.databind.exc.MismatchedInputException;
import jakarta.ws.rs.core.Response;
import jakarta.ws.rs.ext.ExceptionMapper;
import jakarta.ws.rs.ext.Provider;

import java.util.Map;

/**
 * Undecodable request bodies (malformed JSON, wrong types, invalid epoch dates) use the validation error shape.
 * Quarkus registers its own mapper for {@link MismatchedInputException}, so that type has a mapper of its own.
 */
public final class JsonMappingExceptionMapper {
    private JsonMappingExceptionMapper() {}

    static Response validation(JsonProcessingException exception) {
        return Response.status(400).entity(Map.of("error", "Validation failed", "details", exception.getOriginalMessage())).build();
    }

    @Provider
    public static class Processing implements ExceptionMapper<JsonProcessingException> {
        @Override
        public Response toResponse(JsonProcessingException exception) { return validation(exception); }
    }

    @Provider
    public static class Mismatched implements ExceptionMapper<MismatchedInputException> {
        @Override
        public Response toResponse(MismatchedInputException exception) { return validation(exception); }
    }
}
