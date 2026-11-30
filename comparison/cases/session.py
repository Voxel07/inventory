"""Session and profile endpoints. Tagged `auth`: authentication is outside the parity scope,
but every endpoint is still exercised. `--skip-tag auth` leaves them out."""

from .common import J, R, case, contract, same

AUTH = ("auth",)

CASES = [
    contract("auth.me", "Current account", J("GET", "/api/auth/me", capture={"me": "id", "me_rev": "revision"}), tags=AUTH),
    contract("auth.mobile_navigation_save", "Save mobile navigation preferences",
             J("PUT", "/api/auth/me/mobile-navigation", {"bottom": ["/", "/items", "/orders", "tasks"], "top": [],
                                                         "hidden": [], "inboxInProfile": False}),
             tags=AUTH, ignore=("id", "name", "email", "created", "updated", "revision")),
    contract("auth.mobile_navigation_reset", "Reset mobile navigation preferences",
             J("DELETE", "/api/auth/me/mobile-navigation", expect=(200, 204)),
             tags=AUTH, ignore=("id", "name", "email", "created", "updated", "revision")),
    case("auth.dev_login", "Development sign-in (development profile only)",
         J("POST", "/api/auth/dev-login", {"email": "admin@localhost"}, expect=(200, 401, 403, 404)),
         same(J("POST", "/api/auth/dev-login", {"email": "admin@localhost"}, expect=(200, 401, 403, 404))),
         tags=AUTH),
]

CLEANUP = [
    case("auth.logout", "Sign out (runs last)", J("POST", "/api/auth/logout", actor="admin2", expect=(200, 204, 401, 403)),
         R("POST", "/api/auth/logout", actor="admin2", expect=(200, 204, 303, 401, 403, 404)), tags=AUTH),
]

RUST_ONLY = []
