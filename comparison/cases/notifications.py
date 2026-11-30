"""In-app notices, delivery settings and the action inbox."""

from .common import LIST, J, contract

CASES = [
    contract("notifications.list", "Notices", J("GET", "/api/notifications", query=LIST,
                                                capture={"notification": "[0].id"})),
    contract("notifications.unread", "Unread notices",
             J("GET", "/api/notifications", query={"unread": True, **LIST})),
    contract("notifications.unread_count", "Unread count", J("GET", "/api/notifications/unread-count")),
    contract("notifications.read", "Mark one notice read",
             J("PATCH", "/api/notifications/{notification}/read", expect=(200, 204))),
    contract("notifications.read_all", "Mark all notices read",
             J("POST", "/api/notifications/read-all", lambda c: {"before": c.at(days=1)}, expect=(200, 204))),
    contract("notifications.settings", "Delivery settings", J("GET", "/api/notifications/settings")),
    contract("notifications.settings_save", "Save a personal ntfy topic",
             J("PUT", "/api/notifications/settings", lambda c: {"ntfyTopic": f"{c.tag}-topic-unguessable",
                                                                "webhookUrl": None})),
    contract("notifications.settings_reserved", "Reserved administrator topic is rejected",
             J("PUT", "/api/notifications/settings", {"ntfyTopic": "inventory-items", "webhookUrl": None},
               expect=400)),
    contract("notifications.settings_private_webhook", "Webhook to a private address is rejected",
             J("PUT", "/api/notifications/settings", {"ntfyTopic": None, "webhookUrl": "https://127.0.0.1/hook"},
               expect=400)),
    contract("notifications.ntfy_test", "ntfy test without a configured server",
             J("POST", "/api/notifications/settings/ntfy-test", expect=(204, 400, 502))),
    contract("notifications.webhook_test", "Webhook test without a saved URL",
             J("POST", "/api/notifications/settings/webhook-test", expect=(204, 400, 502))),
    contract("notifications.settings_clear", "Clear the topic",
             J("PUT", "/api/notifications/settings", {"ntfyTopic": None, "webhookUrl": None})),
    contract("inbox.list", "Action inbox (this run's tasks)",
             J("GET", "/api/action-inbox", capture={"inbox_key": "[?title^={tag}].key"}),
             select="[?title~={tag}]"),
    contract("inbox.remind", "Set a reminder for a task",
             J("PUT", "/api/action-inbox/reminder", lambda c: {"key": c["inbox_key"], "remindAt": c.at(days=1)},
               expect=(200, 204))),
    contract("inbox.remind_unknown", "Reminder for a task that no longer exists",
             J("PUT", "/api/action-inbox/reminder", {"key": "pickup:00000000-0000-4000-8000-000000000000",
                                                     "remindAt": None}, expect=404)),
    contract("inbox.list_reminded", "The reminder shows on the task",
             J("GET", "/api/action-inbox"), select="[?title~={tag}]"),
]

RUST_ONLY = []
