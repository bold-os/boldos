import Foundation
import Testing

@testable import PowerReading

@Suite struct PowerReadingTests {
    @Test func decodesALittleEndianFloat() {
        // 12.5 is 0x41480000: little-endian bytes 00 00 48 41.
        #expect(decodeFloat([0x00, 0x00, 0x48, 0x41]) == 12.5)
        #expect(decodeFloat([0x00, 0x00]) == nil)
    }

    @Test func theSanityRule() {
        for bad in [0.0, -1.0, 1000.5, Double.nan, Double.infinity] { #expect(!isSane(bad)) }
        for good in [0.01, 12.4, 1000.0] { #expect(isSane(good)) }
        #expect(!isSane(nil))
    }

    @Test func aDesktopTakesTheFirstSaneKey() {
        var r = Raw()
        r.smc = ["PSTR": 0, "PDTR": 13.2, "PD0R": 13.1]  // a Mac Studio reads 0 on PSTR
        #expect(choose(r) == Reading(watts: 13.2, source: "smc:PDTR"))
        r.smc = ["PSTR": 12.4, "PDTR": 12.1]
        #expect(choose(r)?.source == "smc:PSTR")
        r.smc = ["PSTR": .nan, "PDTR": -3, "PD0R": 5000]
        #expect(choose(r) == nil)
    }

    @Test func aLaptopPrefersTheBatteryRegistry() {
        var r = Raw()
        r.smc = ["PSTR": 35, "PDTR": 0.56]
        r.systemPowerInMW = 34_000
        #expect(choose(r) == Reading(watts: 34, source: "battery:SystemPowerIn"))
        r.systemPowerInMW = 564  // wrong on the test MacBook Pro: 0.56 W at a load of 40 W
        r.systemLoadMW = 39_900
        #expect(choose(r) == Reading(watts: 39.9, source: "battery:SystemLoad"))
        r.systemPowerInMW = 0  // on battery
        r.systemLoadMW = 9_000
        #expect(choose(r) == Reading(watts: 9, source: "battery:SystemLoad"))
        r.systemLoadMW = nil
        #expect(choose(r)?.source == "smc:PSTR")
    }

    @Test func theJsonShape() {
        var r = Raw()
        r.smc = ["PSTR": 12.4]
        let ok = render(r, at: 100)
        #expect(ok == "{\"keys\":{\"PSTR\":12.400},\"scope\":\"system\",\"source\":\"smc:PSTR\",\"t\":100.000,\"watts\":12.400}")
        let none = render(Raw(), at: 100)
        #expect(none.contains("\"watts\":null") && none.contains("\"reason\""))
    }
}
