import { createApi, fakeBaseQuery } from "@reduxjs/toolkit/query/react";

export type WorkerHealth = {
  state: "starting" | "ready" | "draining" | "offline";
  instance_id: string | null;
};

export const pingApi = createApi({
  reducerPath: "pingApi",
  baseQuery: fakeBaseQuery(),
  endpoints: () => ({}),
});
