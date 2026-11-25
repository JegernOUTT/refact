import { render as renderWithProviders } from "../../utils/test-utils";
import { ReviewAuthorityContext, ReviewCacheOwnerContext } from "./readOnly";

const pinFixture = () => () => true;

export function render(
  ...[ui, options]: Parameters<typeof renderWithProviders>
) {
  const wrap = (child: typeof ui) => (
    <ReviewAuthorityContext.Provider value={pinFixture}>
      <ReviewCacheOwnerContext.Provider value="review-test-fixture">
        {child}
      </ReviewCacheOwnerContext.Provider>
    </ReviewAuthorityContext.Provider>
  );
  const result = renderWithProviders(wrap(ui), options);
  return {
    ...result,
    rerender: (next: typeof ui) => result.rerender(wrap(next)),
  };
}
