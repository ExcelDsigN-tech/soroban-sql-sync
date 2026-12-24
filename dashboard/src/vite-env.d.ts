/// <reference types="vite/client" />

interface ImportMetaEnv {
  /** Base URL of the indexer REST API, e.g. `https://indexer.example.com`. */
  readonly VITE_API_URL?: string;
  /** Contracts offered in the events picker, comma or space separated. */
  readonly VITE_CONTRACT_IDS?: string;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
