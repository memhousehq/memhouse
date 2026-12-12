<!-- SPDX-License-Identifier: Apache-2.0 -->
# Fixtures

Every file here was written by hand for these tests, in the shape the vendor's public API
documentation describes. None is a recording of a real account, and every name, address and
id in them is invented.

| File | Models |
|---|---|
| `hubspot_contact.json`, `hubspot_ticket.json` | one result of `POST /crm/v3/objects/<type>/search` (HubSpot CRM API v3) |
| `zendesk_users.json` | an answer of `GET /api/v2/incremental/users/cursor.json` (Zendesk Support API v2) |
| `zendesk_ticket.json` | a ticket of `GET /api/v2/incremental/tickets/cursor.json` with its `GET /api/v2/tickets/<id>/comments.json` |
| `salesforce_query.json` | an answer of `GET /services/data/v61.0/queryAll` (Salesforce REST API) |
| `shopify_customers.json` | an answer of `GET /admin/api/2025-01/customers.json` (Shopify REST Admin API) |
| `mem0_export.json` | the reference Mem0 export of the importer tests (see `docs/importers.md`) |
| `zep_export.json` | the reference Zep export of the importer tests |
| `chatlog.jsonl`, `chatlog_conversations.json` | the reference chat logs of the importer tests |
