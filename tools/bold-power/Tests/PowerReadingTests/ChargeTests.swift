import Foundation
import Testing

@testable import PowerReading

@Suite struct ChargeTests {
    @Test func theFamilyIsChosenByWhichKeysExist() {
        let all: Set<String> = ["bfF0", "bfD0", "bfE0", "CHTE", "CH0B", "CH0C"]
        #expect(chooseFamily(all) == .window)
        #expect(familyOrder(all) == [.window, .chte, .ch0])
        #expect(chooseFamily(["CHTE", "CH0B", "CH0C"]) == .chte)
        #expect(chooseFamily(["CH0B", "CH0C"]) == .ch0)
        #expect(chooseFamily(["CH0B"]) == .none)  // half a family is no family
        #expect(chooseFamily(["bfF0", "bfD0"]) == .none)
        #expect(chooseFamily([]) == .none)
        // The adapter and discharge keys are never probed.
        #expect(Set(chargeProbeKeys).isDisjoint(with: ["CH0I", "CH0J", "CHIE"]))
    }

    @Test func theLegacyBytes() {
        #expect(legacyBytes(.chte, on: true, size: 4) == [0, 0, 0, 0])
        #expect(legacyBytes(.chte, on: false, size: 4) == [1, 0, 0, 0])
        #expect(legacyBytes(.ch0, on: true, size: 1) == [0])
        #expect(legacyBytes(.ch0, on: false, size: 1) == [2])
        #expect(validWindow(lower: 75, upper: 80) && !validWindow(lower: 80, upper: 80) && !validWindow(lower: 0, upper: 80))
    }

    @Test func theNativeLimitAndTheJson() {
        let text = "Battery level limits:\n(\n        {\n        chargeSocLimitReason = manualChargeLimit;\n        chargeSocLimitSoc = 100;\n        }\n)\n"
        #expect(parseBattLimit(text) == 100)
        #expect(parseBattLimit("nothing here") == nil)
        // Optimized Charging registers its own row, ahead of the owner's: it is not the owner's limit.
        let optimized = "(\n    {\n        chargeSocLimitReason = optimizedBatteryCharging;\n        chargeSocLimitSoc = 80;\n    }\n)\n"
        #expect(parseBattLimit(optimized) == nil)
        var s = ChargeStatus()
        s.percent = 80
        s.charging = false
        s.onAC = true
        s.present = ["CHTE"]
        #expect(renderCharge(s, at: 1) == "{\"charging\":false,\"family\":\"CHTE\",\"gated\":[],\"keys\":[\"CHTE\"],\"native\":{\"enabled\":false,\"exact\":false,\"limit\":null,\"override\":false,\"stepped_back\":null,\"steps\":[],\"supported\":false,\"target\":null},\"native_limit\":null,\"on_ac\":true,\"percent\":80.0,\"t\":1.000,\"temp_c\":null,\"window\":null}")
    }

    @Test func theNativeFamilyIsChosenByCapabilityWhenNoSMCFamilyIsUsable() {
        // SMC keys gated or absent (nothing present) and PowerUI supported: native.
        #expect(chooseFamily([], nativeSupported: true) == .native)
        #expect(chooseFamily([], nativeSupported: false) == .none)
        // A usable SMC family always wins, whatever the macOS version.
        #expect(chooseFamily(["CHTE"], nativeSupported: true) == .chte)
        var s = ChargeStatus()
        s.gated = ["bfF0", "bfD0", "bfE0"]
        s.native.supported = true
        s.native.steps = [80, 85, 90, 95, 100]
        s.native.exact = true
        s.native.enabled = true
        s.native.limit = 80
        let json = renderCharge(s, at: 1)
        #expect(json.contains("\"family\":\"native\""))
        #expect(json.contains("\"native\":{\"enabled\":true,\"exact\":true,\"limit\":80,\"override\":false,\"stepped_back\":null,\"steps\":[80,85,90,95,100],\"supported\":true,\"target\":null}"))
    }

    @Test func theNativeTargetIsExactOrTheNextStepUp() {
        let steps = [80, 85, 90, 95, 100]
        #expect(nativeTarget(60, exact: true, steps: steps) == 60)
        #expect(nativeTarget(9, exact: true, steps: steps) == nil)  // 10 is the lowest limit
        #expect(nativeTarget(97, exact: false, steps: steps) == nil)  // 96 to 99: no step but 100, which is "no limit"
        #expect(nativeTarget(60, exact: false, steps: steps) == 80)
        #expect(nativeTarget(81, exact: false, steps: steps) == 85)
        #expect(nativeTarget(95, exact: false, steps: steps) == 95)
        #expect(nativeTarget(96, exact: false, steps: steps) == nil)  // only 100 is above: that is "no limit", not a target
        #expect(nativeTarget(100, exact: true, steps: steps) == nil)
        #expect(nativeTarget(0, exact: true, steps: steps) == nil)
    }

    @Test func theOwnersSavedLimitRoundTrips() {
        let o = OwnerLimit(enabled: true, limit: 85)
        #expect(o.json() == "{\"enabled\":true,\"limit\":85}")
        #expect(OwnerLimit(json: o.json()) == o)
        #expect(OwnerLimit(json: "{\"enabled\":false,\"limit\":100}") == OwnerLimit(enabled: false, limit: 100))
        #expect(OwnerLimit(json: "junk") == nil)
        #expect(OwnerLimit(json: "{\"enabled\":true,\"limit\":0}") == nil)
        let pm = "Battery level limits:\n(\n        {\n        Terminated = 0;\n        chargeSocLimitReason = manualChargeLimit;\n        chargeSocLimitSoc = 80;\n    },\n        {\n        Terminated = 1;\n        chargeSocLimitReason = manualChargeLimit;\n        chargeSocLimitSoc = 70;\n    },\n        {\n        Terminated = 0;\n        chargeSocLimitReason = other;\n        chargeSocLimitSoc = 60;\n    }\n)\n"
        #expect(registeredManualLimits(pm) == [80])
        // The restore: the owner's limit comes back; none or 100 disables; a non-step value without the exact path disables.
        let steps = [80, 85, 90, 95, 100]
        #expect(restoreAction(o, exact: false, steps: steps) == .limit(85))
        #expect(restoreAction(OwnerLimit(enabled: false, limit: 100), exact: true, steps: steps) == .disable)
        #expect(restoreAction(OwnerLimit(enabled: true, limit: 100), exact: true, steps: steps) == .disable)
        #expect(restoreAction(OwnerLimit(enabled: true, limit: 70), exact: true, steps: steps) == .limit(70))
        #expect(restoreAction(OwnerLimit(enabled: true, limit: 70), exact: false, steps: steps) == .disableUnrestorable(70))
        // The owner's setting is not saved during macOS's one-time full charge (state 2: the client says 100).
        #expect(ownerSetting(featureState: 2, limitValue: nil, agent: (true, 100)) == nil)
        #expect(ownerSetting(featureState: 1, limitValue: 85, agent: (true, 100)) == OwnerLimit(enabled: true, limit: 85))
        #expect(ownerSetting(featureState: nil, limitValue: nil, agent: (false, 100)) == OwnerLimit(enabled: false, limit: 100))
        // The override: the preference says so when readable; else the flag counts only while charging.
        #expect(overrideActive(featureState: 2, flagSet: false, charging: false))
        #expect(!overrideActive(featureState: 1, flagSet: true, charging: true))
        #expect(overrideActive(featureState: nil, flagSet: true, charging: true))
        #expect(!overrideActive(featureState: nil, flagSet: true, charging: false))
    }
}
