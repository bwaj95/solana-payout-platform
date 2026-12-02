import { DEVNET_RPC_URL } from "../../clients/solana/network";

export function readDevnetScriptConfig() {
    return {
        apiBaseUrl:
            process.env.API_BASE_URL ?? "http://127.0.0.1:8080",

        rpcUrl:
            process.env.SOLANA_RPC_URL ?? DEVNET_RPC_URL,
    };
}