"""Event occurrences and factions. Rust implements the Quarkus event contract."""

from .common import LIST, J, contract, event_type


def _event(c, name, start, end, **extra):
    return {"eventType": event_type(c), "name": c.name(name), "startDate": c.day(start), "endDate": c.day(end),
            "status": "planned", **extra}


CASES = [
    contract("events.create_faction", "Create a faction for the run's event type",
             J("POST", "/api/factions", lambda c: {"eventType": event_type(c), "name": c.name("Red"), "slug": "red"},
               capture={"faction": "id"})),
    contract("events.create_faction_duplicate", "Faction slugs are unique per event type",
             J("POST", "/api/factions", lambda c: {"eventType": event_type(c), "name": c.name("Red 2"), "slug": "red"},
               expect=409)),
    contract("events.factions", "Factions of the event type",
             J("GET", "/api/factions", query=lambda c: {"eventType": event_type(c)})),
    contract("events.factions_lowercase", "Event types match case-insensitively",
             J("GET", "/api/factions", query=lambda c: {"eventType": c.tag})),
    contract("events.create", "Create an event occurrence",
             J("POST", "/api/events", lambda c: _event(c, "Event", 10, 12), capture={"event": "id"})),
    contract("events.create_previous", "Create last year's event",
             J("POST", "/api/events", lambda c: _event(c, "Event last year", -355, -353), capture={"event_prev": "id"})),
    contract("events.create_deletable", "Create an event that will be deleted",
             J("POST", "/api/events", lambda c: _event(c, "Event to delete", 40, 41), capture={"event_del": "id"})),
    contract("events.create_default_name", "A missing name defaults to the event type and year",
             J("POST", "/api/events", lambda c: {"eventType": event_type(c), "startDate": c.day(60)},
               capture={"event_default": "id"})),
    contract("events.create_invalid_dates", "End before start is rejected",
             J("POST", "/api/events", lambda c: _event(c, "Bad", 5, 1), expect=400)),
    contract("events.create_non_midnight", "Calendar dates must be midnight UTC",
             J("POST", "/api/events", lambda c: {**_event(c, "Bad time", 5, 6), "startDate": c.day(5) + 3_600_000},
               expect=400)),
    contract("events.get", "Read the event", J("GET", "/api/events/{event}")),
    contract("events.list", "Events of the run's event type",
             J("GET", "/api/events", query=lambda c: {"eventType": event_type(c), **LIST})),
    contract("events.list_status", "Filter events by status",
             J("GET", "/api/events", query=lambda c: {"eventType": event_type(c), "status": "planned", **LIST})),
    contract("events.list_page", "Events, page 2 of size 1",
             J("GET", "/api/events", query=lambda c: {"eventType": event_type(c), "page": 1, "size": 1})),
    contract("events.update", "Edit the event and set an order deadline",
             J("PATCH", "/api/events/{event}", lambda c: _event(c, "Event", 10, 12, notes="edited",
                                                                orderDeadline=c.at(days=9)))),
    contract("events.update_planned_quantities", "Set planned quantities",
             J("PATCH", "/api/events/{event}", lambda c: _event(c, "Event", 10, 12, notes="edited",
                                                                orderDeadline=c.at(days=9),
                                                                plannedQuantities={c["item_bulk"]: 6}))),
    contract("events.types", "Known event types (includes the run's type)", J("GET", "/api/event-types"),
             select="[?$~={TAG}]"),
]

CLEANUP = [
    contract("events.delete", "Delete an unreferenced event", J("DELETE", "/api/events/{event_del}", expect=(200, 204))),
    contract("events.delete_referenced", "Events referenced by orders cannot be deleted (204 without the order suite)",
             J("DELETE", "/api/events/{event}", expect=(204, 409))),
]
