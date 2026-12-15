package org.ash.inventory.operations.adapter.rest;

import org.ash.inventory.platform.api.ApiException;

import jakarta.ws.rs.core.Response;
import jakarta.ws.rs.ext.ExceptionMapper;
import jakarta.ws.rs.ext.Provider;

import java.util.Map;

@Provider
public class ApiExceptionMapper implements ExceptionMapper<ApiException> {
    @Override
    public Response toResponse(ApiException exception) {
        var status = Response.Status.fromStatusCode(exception.status);
        return Response.status(exception.status)
                .type("application/problem+json")
                .entity(new ProblemDetails("about:blank", status == null ? "Request failed" : status.getReasonPhrase(),
                        exception.status, exception.getMessage(), exception.getMessage(), exception.details))
                .build();
    }

    /** Only exception mappers return it, so the REST build steps never register it: without this, native images answer 500. */
    @io.quarkus.runtime.annotations.RegisterForReflection
    public record ProblemDetails(String type, String title, int status, String detail, String error, Map<String, Object> details) {}
}
