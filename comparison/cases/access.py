"""Private inventory, sharing groups, user access and account lifecycle.

Authentication itself (sign-in, tokens) is out of scope; these cases use the
configured actors and compare authorization behaviour.
"""

from .common import CATEGORY, J, R, case, same, contract


def _group(c, name, members, revision=0, **extra):
    return {"name": c.name(name), "memberIds": members, "revision": revision, "reason": "comparison", **extra}


_SHARING = {"private": ("privateResource", "privateResource"), "publicUse": ("publicUse", "publicUse"),
            "grants": ("grants[*].name", "grants[*].name")}

CASES = [
    case("access.people", "Active people for pickers", J("GET", "/api/access/people", capture={"me_person": "[0].id"}),
         same(J("GET", "/api/access/people", capture={"me_person": "[0].id"}))),
    contract("access.private_item", "Create a private item",
         J("POST", "/api/items", lambda c: {"name": c.name("Private drone"), "sku": c.sku("PRIV"),
                                            "category": CATEGORY, "amount": 1, "privateResource": True,
                                            "publicUse": False}, capture={"item_priv": "id"}), unordered=("sources",)),
    contract("access.private_hidden", "Other staff cannot see the private item", J("GET", "/api/items/{item_priv}", actor="warehouse", expect=404)),
    contract("access.tenant_no_company", "Tenants cannot read company items", J("GET", "/api/items/{item_bulk}", actor="tenant", expect=(403, 404))),
    contract("access.tenant_no_orders", "Tenants cannot reach organization APIs", J("GET", "/api/orders/faction", actor="tenant", expect=403)),
    contract("access.group_create", "Create a sharing group", J("POST", "/api/access/groups", lambda c: _group(c, "Crew", [c["warehouse_id"]]),
           capture={"group": "id", "group_rev": "revision"})),
    contract("access.group_update", "Rename the group", J("PATCH", "/api/access/groups/{group}", lambda c: _group(c, "Crew renamed", [c["warehouse_id"]],
                                                                   c["group_rev"]), capture={"group_rev": "revision"})),
    contract("access.groups", "Visible groups", J("GET", "/api/access/groups")),
    contract("access.policy_get", "Sharing of the private item", J("GET", "/api/access/{kind}/{item_priv}", params={"kind": "items"}, capture={"policy_rev": "revision"})),
    contract("access.policy_share", "Share it with the group and make it publicly available", J("PUT", "/api/access/{kind}/{item_priv}", lambda c: {
             "revision": c["policy_rev"], "grants": [{"groupId": c["group"], "canEdit": False}], "publicUse": True},
           params={"kind": "items"})),
    contract("access.shared_visible", "Group members now see it", J("GET", "/api/items/{item_priv}", actor="warehouse")),
    contract("access.location_policy", "Sharing of a storage location", J("GET", "/api/access/{kind}/{section}", params={"kind": "storage-locations"})),
    contract("access.group_delete", "Delete the group", J("POST", "/api/access/groups/{group}/delete", lambda c: {"revision": c["group_rev"], "reason": "done"},
           expect=(200, 204))),
    # Responsibility
    contract("responsibility.get", "Responsible person of an item",
         J("GET", "/api/items/{item_bulk}/responsibility")),
    case("responsibility.people", "Candidates for responsibility",
         J("GET", "/api/items/{item_bulk}/responsibility/people"),
         R("GET", "/api/items/{item_bulk}/responsibility/people"),
         fields={"actor": ("[?id={me}].name", "[?id={me}].name")}),
    contract("responsibility.save", "Set a free-text contact",
         J("PATCH", "/api/items/{item_bulk}/responsibility", {"responsiblePersonId": None,
                                                              "responsiblePersonName": "Comms lead"})),
    # Users and access management
    contract("users.list", "Account directory", J("GET", "/api/users"), select="[?id={victim_id}]"),
    case("users.assignable", "Assignable users", J("GET", "/api/users/assignable"),
         R("GET", "/api/users/assignable")),
    contract("users.update_access", "Give the throwaway account the ASH role",
             J("PATCH", "/api/users/{victim_id}", lambda c: {"roles": ["ash"], "factions": [], "revision": c["victim_rev"],
                                                            "reason": "comparison"}, capture={"victim_rev": "revision"})),
    contract("users.self_deactivation_rejected", "Administrators cannot deactivate themselves",
         J("PATCH", "/api/users/{me}/lifecycle", lambda c: {"active": False, "revision": c["me_rev"],
                                                           "reason": "comparison"}, expect=400)),
    contract("users.history", "Access history of an account", J("GET", "/api/users/{victim_id}/history")),
    contract("users.lifecycle", "Obligations before deactivation", J("GET", "/api/users/{victim_id}/lifecycle", capture={"victim_lifecycle_rev": "revision"})),
    contract("users.deactivate", "Deactivate the throwaway account",
         J("PATCH", "/api/users/{victim_id}/lifecycle", lambda c: {
             "active": False, "revision": c["victim_lifecycle_rev"], "reason": "left"}, expect=204)),
    contract("users.lifecycle_after", "Read status after deactivation", J("GET", "/api/users/{victim_id}/lifecycle", capture={"victim_rev": "revision"})),
    contract("users.transfer", "Transfer ownership to a successor", J("POST", "/api/users/{victim_id}/lifecycle/transfer", lambda c: {
             "successorId": c["me"], "policyIds": [], "reason": "left"}, expect=(200, 400))),
    case("users.personal_data_export", "Personal-data ZIP export",
         J("GET", "/api/users/{victim_id}/personal-data/export", accept="application/zip"),
         same(J("GET", "/api/users/{victim_id}/personal-data/export", accept="application/zip")),
         fields={"type": ("header:Content-Type", "header:Content-Type"),
                 "disposition": ("header:Content-Disposition", "header:Content-Disposition")}),
    contract("users.personal_data_export_unknown", "Export of an unknown account",
             J("GET", "/api/users/{=00000000-0000-4000-8000-000000000000}/personal-data/export",
               accept="application/zip", expect=404)),
    contract("users.pseudonymize_blank", "Pseudonymization needs a reason",
             J("POST", "/api/users/{victim_id}/personal-data/pseudonymize", lambda c: {
                 "revision": c["victim_rev"], "reason": " "}, expect=400)),
    contract("users.pseudonymize", "Pseudonymize the throwaway account",
             J("POST", "/api/users/{victim_id}/personal-data/pseudonymize", lambda c: {
                 "revision": c["victim_rev"], "reason": "erasure request"})),
    case("users.pseudonymized", "The account carries only its alias",
         J("GET", "/api/users", query={"page": 0, "size": 200}),
         same(J("GET", "/api/users", query={"page": 0, "size": 200})),
         fields={"role": ("[?id={victim_id}].role", "[?id={victim_id}].role"),
                 "active": ("[?id={victim_id}].active", "[?id={victim_id}].active")}),
]

# Runs first so the actor accounts exist before they are referenced.
SETUP = [
    contract("users.provision_actors", "Each configured actor signs in once", J("GET", "/api/auth/me", actor="warehouse", capture={"warehouse_id": "id"})),
    contract("users.provision_victim", "Provision a throwaway account", J("GET", "/api/auth/me", actor="victim", capture={"victim_id": "id", "victim_rev": "revision"})),
    case("users.provision_others", "Provision the remaining actors",
         J("GET", "/api/auth/me", actor="read_only"), same(J("GET", "/api/auth/me", actor="read_only"))),
    case("users.provision_tenant", "Provision the tenant", J("GET", "/api/auth/me", actor="tenant"),
         same(J("GET", "/api/auth/me", actor="tenant"))),
    case("users.provision_admin2", "Provision the second admin", J("GET", "/api/auth/me", actor="admin2"),
         same(J("GET", "/api/auth/me", actor="admin2"))),
]
