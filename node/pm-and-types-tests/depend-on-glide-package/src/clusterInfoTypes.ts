import {
    ClusterResponse,
    GlideClusterClient,
    InfoOptions,
    RequestError,
    RouteOption,
} from "@valkey/valkey-glide";

type Equals<A, B> =
    (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2
        ? true
        : false;

export const clusterInfoTypes: [
    Equals<
        Parameters<GlideClusterClient["info"]>,
        [options?: { sections?: InfoOptions[] } & RouteOption]
    >,
    Equals<
        ReturnType<GlideClusterClient["info"]>,
        Promise<ClusterResponse<string>>
    >,
    Equals<
        Parameters<GlideClusterClient["infoWithPartialResults"]>,
        [
            options?: {
                sections?: InfoOptions[];
                route?: "allPrimaries" | "allNodes";
            },
        ]
    >,
    Equals<
        ReturnType<GlideClusterClient["infoWithPartialResults"]>,
        Promise<Record<string, string | RequestError>>
    >,
] = [true, true, true, true];

export async function singleNodeRouteIsRejected(client: GlideClusterClient) {
    // @ts-expect-error A single node has no per-node map; use info().
    await client.infoWithPartialResults({ route: "randomNode" });
}
