from .common import J, contract


def _attendee(c, name, **extra):
    body = {"personName": c.name(name), "arrivesAt": c.at(days=10, hours=8), "leavesAt": c.at(days=12, hours=18),
            "foodStampsIssued": False, "notes": None,
            "roles": [{"role": "faction_leader", "factionId": c["faction"], "assignment": None}]}
    body.update(extra)
    return body


def _timeline(c, title, category="in_game", **extra):
    return {"category": category, "title": c.name(title), "startsAt": c.at(days=10, hours=9),
            "endsAt": c.at(days=10, hours=11), "owner": "HQ", "location": "Gate", "status": "planned",
            "description": None, **extra}


_PERSON = {"name": ("name", "name")}
_ATTENDEE = {"person": ("person.name", "person.name"), "roles": ("roles[*].role", "roles[*].role"),
             "main": ("mainMealStamps", "mainMealStamps"), "breakfast": ("breakfastStamps", "breakfastStamps")}
_TIMELINE = {"title": ("title", "title"), "category": ("category", "category"), "status": ("status", "status")}


def _both(id, title, method, path, body=None, capture=None, fields=None, expect=None):
    """Rust implements the Quarkus logistics contract: identical request, full response diff."""
    return contract(id, title, J(method, path, body, capture=capture or {}, expect=expect))


CASES = [
    _both("logistics.person_create", "Add a person to the shared directory", "POST", "/api/event-people",
          lambda c: {"name": c.name("Alex"), "userId": None}, {"person": "id"}, _PERSON),
    _both("logistics.person_update", "Rename the person", "PUT", "/api/event-people/{person}",
          lambda c: {"name": c.name("Alex Renamed"), "userId": None}, fields=_PERSON),
    contract("logistics.people", "Directory (this run's people)", J("GET", "/api/event-people"),
             select="[?name~={tag}]"),
    contract("logistics.accounts", "Accounts that can be linked (own row)", J("GET", "/api/event-people/accounts"),
             select="[?id={me}]"),
    _both("logistics.attendee_create", "Register an attendee with a faction role", "POST",
          "/api/events/{event}/attendees", lambda c: _attendee(c, "Alex Renamed", personId=c["person"]),
          {"attendee": "id"}, _ATTENDEE),
    _both("logistics.attendee_update", "Extend the attendee's stay", "PUT", "/api/events/{event}/attendees/{attendee}",
          lambda c: _attendee(c, "Alex Renamed", personId=c["person"], leavesAt=c.at(days=13, hours=12)),
          fields=_ATTENDEE),
    _both("logistics.attendee_crew", "Register event crew without an account", "POST",
          "/api/events/{event}/attendees", lambda c: _attendee(c, "Crew", roles=[
              {"role": "event_crew", "factionId": None, "assignment": "Kitchen"}]), {"attendee_crew": "id"},
          _ATTENDEE),
    contract("logistics.attendees", "Attendee list with food stamps", J("GET", "/api/events/{event}/attendees")),
    contract("logistics.catering_get", "Catering rates", J("GET", "/api/events/{event}/catering")),
    _both("logistics.catering_update", "Change catering rates", "PUT", "/api/events/{event}/catering",
          {"dailyMainMealStamps": 3, "dailyBreakfastStamps": 1, "firstDayMainMealStamps": 2}),
    _both("logistics.timeline_create", "Add an in-game entry", "POST", "/api/events/{event}/timeline",
          lambda c: _timeline(c, "Opening"), {"timeline": "id"}, _TIMELINE),
    _both("logistics.timeline_prep", "Add a preparation entry before the event", "POST", "/api/events/{event}/timeline",
          lambda c: _timeline(c, "Setup", "preparation", startsAt=c.at(days=8), endsAt=c.at(days=9)),
          {"timeline_prep": "id"}, _TIMELINE),
    _both("logistics.timeline_update", "Mark the entry done", "PUT", "/api/events/{event}/timeline/{timeline}",
          lambda c: _timeline(c, "Opening", status="completed"), fields=_TIMELINE),
    contract("logistics.timeline", "Timeline list", J("GET", "/api/events/{event}/timeline")),
    _both("logistics.timeline_delete", "Delete a timeline entry", "DELETE",
          "/api/events/{event}/timeline/{timeline_prep}", expect=(200, 204)),
    _both("logistics.attendee_delete", "Remove an attendee", "DELETE", "/api/events/{event}/attendees/{attendee_crew}",
          expect=(200, 204)),
]

CLEANUP = [
    _both("logistics.person_delete_in_use", "A person with attendances cannot be deleted", "DELETE",
          "/api/event-people/{person}", expect=(200, 204, 409)),
]

RUST_ONLY = []
