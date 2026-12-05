import { useState } from "react";
import { Button, FieldText } from "../../components/ui";
import { useLazyGetSkillCatalogsQuery } from "../../services/refact/extensionsMarketplace";
import styles from "./PublicSkillCatalogs.module.css";

const diagnosticLabels: Record<string, string | undefined> = {
  "rate-limited": "Rate limited by the provider",
  "rate-budget-exhausted": "Local request budget reached",
  "provider-busy": "Another request is already running",
  "transport-failure": "Could not connect to the provider",
  "http-failure": "Provider request failed",
  "provider-failure": "Provider reported a failure",
  "pagination-limit": "Only the first results are shown; narrow your search",
  "invalid-pagination": "Provider returned invalid pagination",
  "response-too-large": "Provider response exceeded the size limit",
  "too-many-rows": "Provider response contained too many results",
  "invalid-response": "Provider returned an invalid response",
  "skipped-rows": "Some provider results could not be used",
};

export function PublicSkillCatalogs() {
  const [query, setQuery] = useState("");
  const [discover, { currentData, isFetching, isError }] =
    useLazyGetSkillCatalogsQuery();
  const providers = currentData?.providers ?? [];
  const labels = new Map(providers.map(({ id, label }) => [id, label]));

  return (
    <details className={styles.panel}>
      <summary>Public skill catalogs</summary>
      <p>
        Search public directories or leave the query blank to browse. Your
        search terms are sent to enabled online providers. These results are
        discovery only and cannot be installed from this panel.
      </p>
      <form
        className={styles.form}
        onSubmit={(event) => {
          event.preventDefault();
          const q = query.trim();
          void discover(q ? { q } : {});
        }}
      >
        <FieldText
          aria-label="Search public skill catalogs"
          placeholder="Search public skill catalogs…"
          value={query}
          onChange={setQuery}
          maxLength={128}
        />
        <Button type="submit" size="sm" disabled={isFetching}>
          Search catalogs
        </Button>
      </form>
      <div role="status">
        {isFetching && "Searching public skill catalogs…"}
        {isError &&
          "Could not load public skill catalogs. Check the local catalog configuration or try again."}
      </div>
      {!isFetching && !isError && currentData && (
        <>
          <ul aria-label="Public catalog provider statuses">
            {providers.map((provider) => {
              const messages = [
                provider.reason,
                ...provider.diagnostics.map(
                  (diagnostic) => diagnosticLabels[diagnostic.code],
                ),
              ].filter(Boolean);
              return (
                <li key={provider.id}>
                  <strong>{provider.label}:</strong>{" "}
                  {messages.length ? messages.join(" · ") : "Enabled"}
                </li>
              );
            })}
          </ul>
          {currentData.groups.length === 0 ? (
            <p>No public catalog matches.</p>
          ) : (
            <ul className={styles.results} aria-label="Public catalog results">
              {currentData.groups.map(({ primary, alternatives }) => (
                <li
                  key={JSON.stringify([primary.source_id, primary.external_id])}
                >
                  <strong>{primary.name}</strong>
                  {primary.version && ` (${primary.version})`}
                  <p>{primary.description}</p>
                  <p>
                    Source: {labels.get(primary.source_id) ?? primary.source_id}
                    {alternatives.length > 0 &&
                      ` · Also listed by ${Array.from(
                        new Set(
                          alternatives.map(
                            ({ source_id }) =>
                              labels.get(source_id) ?? source_id,
                          ),
                        ),
                      ).join(", ")}`}
                  </p>
                </li>
              ))}
            </ul>
          )}
        </>
      )}
    </details>
  );
}
