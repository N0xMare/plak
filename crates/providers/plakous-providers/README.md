# plakous-providers

Provider adapters, protocol families, bounded HTTP transport, and credential
foundations for Plakous. This is a published-internal package: it releases with
the exact `plakous` facade cohort and carries no direct-use compatibility
promise. Embed through the facade instead.

There is no default provider. Provider selectors enable only their wire
families, and native subscription authentication is selected separately.
