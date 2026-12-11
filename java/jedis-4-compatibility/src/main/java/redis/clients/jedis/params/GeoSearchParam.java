/** Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0 */
package redis.clients.jedis.params;

import redis.clients.jedis.GeoCoordinate;

/**
 * Thin GeoSearchParam for this compatibility module; see AbstractGeoSearchParam for implementation.
 */
public final class GeoSearchParam extends AbstractGeoSearchParam<GeoSearchParam> {

    private GeoSearchParam() {
        super();
    }

    public static GeoSearchParam fromMember(String member) {
        GeoSearchParam param = new GeoSearchParam();
        param.fromMember = member;
        return param;
    }

    public static GeoSearchParam fromLonLat(double longitude, double latitude) {
        GeoSearchParam param = new GeoSearchParam();
        param.fromCoordinate = new GeoCoordinate(longitude, latitude);
        return param;
    }

    // Jedis 4 ignores a count of zero or less, so the search stays unlimited.
    @Override
    public GeoSearchParam count(int count) {
        return count > 0 ? super.count(count) : this;
    }

    // Jedis 4 ignores a count of zero or less, and the any flag with it.
    @Override
    public GeoSearchParam count(int count, boolean any) {
        return count > 0 ? super.count(count, any) : this;
    }
}
