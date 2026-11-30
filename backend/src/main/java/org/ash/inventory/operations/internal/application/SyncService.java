package org.ash.inventory.operations.internal.application;

import org.ash.inventory.operations.internal.contract.ApiModels;
import org.ash.inventory.operations.internal.contract.dto.ApiResponses;
import org.ash.inventory.operations.internal.model.DomainEnums;
import org.ash.inventory.operations.internal.projection.ApiMapper;
import org.ash.inventory.operations.internal.security.ActorService;
import org.ash.inventory.platform.api.ApiException;
import org.ash.inventory.platform.telemetry.InventoryTelemetry;

import jakarta.enterprise.context.ApplicationScoped;

import com.fasterxml.jackson.databind.ObjectMapper;
import io.quarkus.narayana.jta.QuarkusTransaction;
import jakarta.validation.Valid;
import io.opentelemetry.api.common.Attributes;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.ArrayList;
import java.util.Map;
import java.util.UUID;

@ApplicationScoped
public class SyncService {
    /** Tenant replay is limited to private-inventory workflows; each handler still authorizes every resource. */
    private static final java.util.Set<String> TENANT_ACTIONS = java.util.Set.of(
            "transaction", "count.submit", "count.recount", "transfer.receive", "return.accept");
    @jakarta.inject.Inject org.ash.inventory.operations.internal.persistence.SyncAuditOrm orm;
    @jakarta.inject.Inject org.ash.inventory.operations.internal.application.ApiQueryService queries;
    @jakarta.inject.Inject jakarta.validation.Validator validator;
    @jakarta.inject.Inject InventoryTelemetry telemetry;
    @jakarta.inject.Inject CountService counts;
    @jakarta.inject.Inject TransferService transfers;
    @jakarta.inject.Inject ReturnSubmissionService returns;
    @jakarta.inject.Inject MemberService members;
    private final ObjectMapper objectMapper;
    private final OrderService orders;
    private final InventoryOperationsService inventory;
    private final ApiMapper mapper;
    private final ActorService actors;
    private final SyncAuditService audits;

    public SyncService(ObjectMapper objectMapper, OrderService orders, InventoryOperationsService inventory,
            ApiMapper mapper, ActorService actors, SyncAuditService audits) {
        this.objectMapper = objectMapper;
        this.orders = orders;
        this.inventory = inventory;
        this.mapper = mapper;
        this.actors = actors;
        this.audits = audits;
    }

    public ApiResponses.SyncBatchResponse sync(@Valid ApiModels.SyncBatch batch) {
        var actor = actors.current();
        for (var action : batch.actions())
            org.ash.inventory.platform.api.Inputs.validateJson(objectMapper.valueToTree(action.payload()));
        return telemetry.call("sync", "batch", "database", () -> {
            telemetry.measure("inventory.sync.batch.size", batch.actions().size(), "{command}", Attributes.empty());
            var results = new ArrayList<ApiResponses.SyncActionResponse>();
            for (var action : batch.actions()) {
                results.add(syncCommand(action, actor.id));
            }
            return new ApiResponses.SyncBatchResponse(results);
        });
    }

    private ApiResponses.SyncActionResponse syncCommand(ApiModels.SyncAction action, UUID actorId) {
        String operation = InventoryTelemetry.syncOperation(action.type());
        try (var activity = telemetry.start("sync", operation, "database")) {
            activity.attribute("inventory.command.id", action.idempotencyKey().toString())
                    .attribute("inventory.command.retry", action.retryCount() == null ? 0 : Math.max(0, action.retryCount()));
            if (action.localTimestamp() != null) telemetry.measure("inventory.sync.queue.age",
                    InventoryTelemetry.ageSeconds(action.localTimestamp()), "s",
                    Attributes.builder().put("operation", operation).build());
            var replayed = new AtomicBoolean();
            try {
                if (!ActorService.seesOrganization(actors.current()) && !TENANT_ACTIONS.contains(action.type())) {
                    String message = "Offline action is not available for tenant accounts";
                    activity.outcome("rejected");
                    return new ApiResponses.SyncActionResponse(action.idempotencyKey(), "rejected", null, message);
                }
                var previous = audits.existing(action.idempotencyKey());
                if (previous != null && (!previous.user.id.equals(actorId)
                        || !previous.operationType.equals(action.type()) || !objectMapper.valueToTree(previous.payload).equals(objectMapper.valueToTree(action.payload())))) {
                    activity.outcome("rejected");
                    return new ApiResponses.SyncActionResponse(action.idempotencyKey(), "rejected", null, "Command ID belongs to a different actor or payload; create a correction with a new ID");
                }
                if (action.supersedes() != null) {
                    var original = audits.existing(action.supersedes());
                    if (original == null || !original.user.id.equals(actorId) || "applied".equals(original.syncStatus)
                            || !original.operationType.equals(action.type()) || action.resolutionNote() == null || action.resolutionNote().isBlank()
                            || action.resolutionNote().length() > 2000 || action.supersedes().equals(action.idempotencyKey())) {
                        activity.outcome("rejected");
                        return new ApiResponses.SyncActionResponse(action.idempotencyKey(), "rejected", null, "Correction requires your failed command and a resolution note");
                    }
                }
                if (previous != null) {
                    replayed.set(true);
                    activity.outcome(previous.syncStatus);
                    return new ApiResponses.SyncActionResponse(action.idempotencyKey(), previous.syncStatus,
                            previous.serverResult, previous.conflictMessage);
                }
                try {
                    Object entity = QuarkusTransaction.requiringNew().call(() -> {
                        orm.lockActor(actorId);
                        var repeated = orm.find(action.idempotencyKey());
                        if (repeated != null) {
                            if (!repeated.user.id.equals(actorId) || !repeated.operationType.equals(action.type())
                                    || !objectMapper.valueToTree(repeated.payload).equals(objectMapper.valueToTree(action.payload()))) throw ApiException.conflict("Command ID already belongs to another payload");
                            replayed.set(true);
                            if ("applied".equals(repeated.syncStatus)) return repeated.serverResult;
                            throw new ApiException("conflict".equals(repeated.syncStatus) ? 409 : 400, repeated.conflictMessage);
                        }
                        if (action.supersedes() != null) {
                            var original = orm.requiredLocked(action.supersedes());
                            UUID root = original.resolutionRoot == null ? original.commandId : original.resolutionRoot;
                            if (orm.hasAppliedCorrection(root)) throw ApiException.conflict("This command already has an applied correction");
                        }
                        Object value = execute(action);
                        audits.record(action, actorId, "applied", value, null);
                        return value;
                    });
                    activity.outcome("applied");
                    return new ApiResponses.SyncActionResponse(action.idempotencyKey(), "applied", entity, null);
                } catch (ApiException exception) {
                    String status = exception.status == 409 ? "conflict" : "rejected";
                    activity.failure(exception);
                    if (exception.status < 500) activity.outcome(status);
                    audits.record(action, actorId, status, null, exception.getMessage());
                    return new ApiResponses.SyncActionResponse(
                            action.idempotencyKey(), status, null,
                            exception.getMessage());
                } catch (RuntimeException exception) {
                    activity.failure(exception);
                    // Details belong in the correlated exception log, not the public batch response/audit payload.
                    String message = "Unexpected sync command failure";
                    audits.record(action, actorId, "rejected", null, message);
                    return new ApiResponses.SyncActionResponse(
                            action.idempotencyKey(), "rejected", null,
                            message);
                }
            } catch (RuntimeException exception) { activity.failure(exception); throw exception; }
            finally {
                activity.attribute("inventory.command.delivery", replayed.get() ? "replay" : "new");
                telemetry.count("inventory.sync.commands", 1, Attributes.builder()
                        .put("operation", operation).put("outcome", activity.outcome())
                        .put("delivery", replayed.get() ? "replay" : "new").build());
            }
        }
    }

    public java.util.List<ApiResponses.SyncAuditResponse> audit(
             String status,
              int page,
              int size) {
        actors.requireAdmin();
        return audits.list(status, page, size).stream().map(mapper::syncAudit).toList();
    }

    private Object execute(ApiModels.SyncAction action) {
        return switch (action.type()) {
            case "count.submit", "count.recount" -> counts.submit(uuid(action.payload(), "countId"),
                    validated(action.payload().get("input"), org.ash.inventory.operations.internal.contract.dto.CountDtos.CountSubmissionInput.class), "count.recount".equals(action.type()));
            case "transfer.receive" -> {
                var value = validated(withKey(action.payload().get("input"), "idempotencyKey", action.idempotencyKey()), org.ash.inventory.operations.internal.contract.dto.TransferDtos.ReceiveInput.class);
                yield transfers.receive(uuid(action.payload(), "transferId"), value);
            }
            case "return.accept" -> {
                var value = returns.acknowledge(uuid(action.payload(), "returnId"), validated(action.payload().get("input"), ApiModels.ReturnDecisionInput.class));
                yield mapper.returnSubmission(value, returns.reportedDamage(java.util.List.of(value)).get(value.id));
            }
            case "member.return" -> {
                var value = validated(withKey(action.payload(), "commandId", action.idempotencyKey()), MemberService.ReturnInput.class);
                yield Map.of("id", members.submitReturn(value));
            }
            case "order.create" -> {
                actors.current();
                if ("general".equals(action.payload().get("kind"))) {
                    var value = validated(action.payload(), ApiModels.GeneralOrderInput.class);
                    yield queries.projectGeneralOrder(orders.createGeneral(new ApiModels.GeneralOrderInput(
                            value.name(), value.purpose(), value.eventOccurrenceId(), value.requestedQuantities(), value.itemRequests(), action.idempotencyKey())));
                }
                if (!"faction".equals(action.payload().get("kind"))) throw ApiException.badRequest("Unknown order kind");
                var value = validated(action.payload(), ApiModels.OrderInput.class);
                yield queries.projectOrder(orders.create(new ApiModels.OrderInput(
                        value.eventType(), value.faction(), value.eventDate(), value.eventOccurrenceId(), value.factionId(),
                        value.requestedPickupDate(), value.pickupLocation(), value.pickupLatitude(), value.pickupLongitude(),
                        value.collectorName(), value.notes(), value.requestedQuantities(),
                        value.requestedAssemblyQuantities(), value.itemRequests(), action.idempotencyKey())));
            }
            case "transaction" -> {
                // Same authorization as online: private editors or organization takeout; other changes need item edit.
                var value = validated(action.payload(), ApiModels.TransactionInput.class);
                var input = new ApiModels.TransactionInput(value.itemId(), value.transactionType(), value.quantityChanged(),
                        value.reason(), value.notes(), value.eventType(), value.faction(), value.assetInstanceId(), value.userId(),
                        action.idempotencyKey(), value.eventOccurrenceId(), value.locationId(), value.lotId(), value.newLot(), value.occurredAt());
                yield mapper.transaction(inventory.transact(input));
            }
            case "order.prepare" -> {
                actors.requireWarehouse();
                UUID orderId = uuid(action.payload(), "orderId");
                Object inputObj = action.payload().get("input");
                if (inputObj == null) {
                    throw ApiException.badRequest("Missing required property 'input' in order.prepare payload");
                }
                var value = validated(inputObj, ApiModels.PreparationInput.class);
                yield queries.projectAnyOrder(orders.prepare(orderId, new ApiModels.PreparationInput(value.preparedQuantities(),
                        value.assetAssignments(), value.acknowledgeShortages(), action.idempotencyKey(), value.notes(), value.sourceAllocations())));
            }
            case "order.transition" -> {
                UUID orderId = uuid(action.payload(), "orderId");
                Object statusObj = action.payload().get("status");
                if (statusObj == null || statusObj.toString().isBlank()) {
                    throw ApiException.badRequest("Missing required property 'status' in order.transition payload");
                }
                DomainEnums.OrderStatus target;
                try {
                    target = DomainEnums.OrderStatus.valueOf(statusObj.toString().trim());
                } catch (IllegalArgumentException e) {
                    throw ApiException.badRequest("Invalid order status: " + statusObj);
                }
                var value = validated(action.payload(), ApiModels.TransitionInput.class);
                yield queries.projectAnyOrder(orders.transition(orderId, target, new ApiModels.TransitionInput(
                        action.idempotencyKey(), value.notes(), value.collectorName(), value.pickupLocation(),
                        value.pickupLatitude(), value.pickupLongitude())));
            }
            case "order.return" -> {
                actors.requireWarehouse();
                UUID orderId = uuid(action.payload(), "orderId");
                Object inputObj = action.payload().get("input");
                if (inputObj == null) {
                    throw ApiException.badRequest("Missing required property 'input' in order.return payload");
                }
                var value = validated(inputObj, ApiModels.ReturnInput.class);
                yield queries.projectAnyOrder(orders.returnItems(orderId,
                        new ApiModels.ReturnInput(value.lines(), value.assets(), action.idempotencyKey(), value.notes())));
            }
            case "damage.create" -> {
                var value = validated(action.payload(), ApiModels.DamageInput.class);
                yield mapper.damage(inventory.reportDamage(new ApiModels.DamageInput(
                        value.itemId(), value.amount(), value.description(), value.severity(), value.orderId(),
                        action.idempotencyKey(), value.assetInstanceId(), value.handoverId(), value.safetyImpact(), value.assemblyId(), value.occurredAt(), value.positionId())));
            }
            default -> throw ApiException.badRequest("Unsupported offline action type: " + action.type());
        };
    }

    @jakarta.transaction.Transactional
    public java.util.List<ApiResponses.SyncAuditResponse> myAudit(int page, int size) {
        var actor = actors.current();
        if (page < 0 || page > 100000 || size < 1 || size > 200) throw ApiException.badRequest("Invalid page bounds");
        return orm.forActor(actor.id, page * size, size).stream().map(mapper::syncAudit).toList();
    }

    @jakarta.transaction.Transactional
    public Map<String, Object> context(UUID id) {
        var actor = actors.current(); var audit = audits.existing(id);
        if (audit == null || !audit.user.id.equals(actor.id)) throw ApiException.notFound("Sync command not found");
        var result = new java.util.LinkedHashMap<String, Object>();
        result.put("command", mapper.syncAudit(audit));
        result.put("checkedAt", java.time.Instant.now());
        if (audit.payload.get("orderId") != null) result.put("order", queries.orderDetail(uuid(audit.payload, "orderId")));
        if (audit.payload.get("itemId") != null) {
            UUID item = uuid(audit.payload, "itemId");
            result.put("item", queries.item(item));
            if (audit.payload.get("assetInstanceId") != null) result.put("assets", queries.itemAssets(item));
        }
        if (audit.payload.get("assemblyId") != null) result.put("assembly", queries.assembly(uuid(audit.payload, "assemblyId")));
        if (audit.payload.get("requestedQuantities") instanceof Map<?, ?> requested) {
            var items = new java.util.ArrayList<Object>();
            for (var key : requested.keySet()) items.add(queries.item(UUID.fromString(key.toString())));
            result.put("requestedItems", items);
        }
        if (audit.payload.get("input") instanceof Map<?, ?> input && input.get("preparedQuantities") instanceof Map<?, ?> quantities) {
            var stock = new java.util.ArrayList<Object>(); var assets = new java.util.ArrayList<Object>();
            for (var key : quantities.keySet()) {
                UUID itemId = UUID.fromString(key.toString());
                stock.add(queries.item(itemId)); assets.addAll(queries.itemAssets(itemId));
            }
            result.put("requestedItems", stock); result.put("assets", assets);
        }
        return result;
    }

    /** The action's command ID replaces any key inside the input before it is validated. */
    private static Object withKey(Object payload, String field, UUID key) {
        if (!(payload instanceof Map<?, ?> fields)) return payload;
        var copy = new java.util.LinkedHashMap<Object, Object>(fields);
        copy.put(field, key.toString());
        return copy;
    }

    private <T> T validated(Object payload, Class<T> type) {
        if (payload == null) throw ApiException.badRequest("Action input is required");
        T value;
        try { value = objectMapper.convertValue(payload, type); }
        catch (IllegalArgumentException invalid) { throw ApiException.badRequest("Invalid action input fields"); }
        var violations = validator.validate(value);
        if (!violations.isEmpty()) throw ApiException.badRequest(violations.stream()
                .map(v -> v.getPropertyPath() + ": " + v.getMessage()).sorted().collect(java.util.stream.Collectors.joining("; ")));
        return value;
    }

    private UUID uuid(Map<String, Object> payload, String key) {
        if (payload == null) {
            throw ApiException.badRequest("Action payload is required");
        }
        Object value = payload.get(key);
        if (value == null || value.toString().isBlank()) {
            throw ApiException.badRequest("Missing required property in sync action payload: " + key);
        }
        try {
            return UUID.fromString(value.toString().trim());
        } catch (IllegalArgumentException e) {
            throw ApiException.badRequest("Invalid UUID format for property '" + key + "': " + value);
        }
    }
}
