#!/usr/bin/env bash
# Writes Senate.xcodeproj (Xcode 27's JSON project format, project.xcproj)
# with `xcrun xcodeproj`, then normalizes it with `xcrun xcprojformatter`.
# The project is checked in; run this again after changing what it says,
# rather than editing the JSON by hand.
#
#   RustCore       runs scripts/build-core.sh (SenateCore.xcframework and
#                  the Swift bindings)
#   SenateCore     the Rust core's Swift bindings over SenateCore.xcframework
#   Senate         the app: Senate/ (synchronized), the shared conversation
#                  page (../shared/web) and Swift (../shared/swift,
#                  synchronized), SwiftTerm
#   SenateTests    unit tests (Swift Testing), hosted by the app
set -euo pipefail

app_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
root="$(cd "$app_dir/../.." && pwd)"
cd "$app_dir"
x() { xcrun xcodeproj "$@" >/dev/null; }
# `set KEY VALUE` for one target (or the project, with no target): a value
# may start with a dash, so it follows `--`. The settings Xcode keeps as
# lists take each word as one value.
set_settings() {
  local target=("$@")
  local key value
  while read -r key value; do
    [[ -n "$key" ]] || continue
    case "$key" in
      OTHER_LDFLAGS|LD_RUNPATH_SEARCH_PATHS|OTHER_SWIFT_FLAGS|ARCHS)
        # shellcheck disable=SC2086
        x setting set-multi ${target[@]+"${target[@]}"} -- "$key" $value ;;
      *)
        x setting set ${target[@]+"${target[@]}"} -- "$key" "$value" ;;
    esac
  done
}

version="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$root/Cargo.toml")"
# The bindings and the library: the project lists them, the build writes them.
[[ -f Generated/senate_app_core.swift ]] || scripts/build-core.sh

# Replace only the generated project file. Keep Package.resolved and xcuserdata.
staged="$(mktemp -d)"
trap 'rm -rf "$staged"' EXIT
xcrun xcodeproj init "$staged/Senate.xcodeproj" >/dev/null
mkdir -p Senate.xcodeproj
cp "$staged/Senate.xcodeproj/project.xcproj" Senate.xcodeproj/

x group add-file Base.xcconfig --group /
x config set Base.xcconfig --group /

# The project's settings, shared by every target.
set_settings <<SETTINGS
SDKROOT iphoneos
SUPPORTED_PLATFORMS iphoneos iphonesimulator
IPHONEOS_DEPLOYMENT_TARGET 27.2
TARGETED_DEVICE_FAMILY 1,2
SWIFT_VERSION 6.0
SWIFT_STRICT_CONCURRENCY complete
MARKETING_VERSION $version
CURRENT_PROJECT_VERSION 1
ENABLE_USER_SCRIPT_SANDBOXING NO
CODE_SIGN_STYLE Automatic
LOCALIZATION_PREFERS_STRING_CATALOGS YES
SWIFT_EMIT_LOC_STRINGS YES
DEAD_CODE_STRIPPING YES
ALWAYS_SEARCH_USER_PATHS NO
ARCHS arm64
SETTINGS

# What Xcode's own templates set per configuration (an `init` project has
# none of it): a debuggable, testable Debug; an optimized Release.
set_settings --config Debug <<SETTINGS
ONLY_ACTIVE_ARCH YES
ENABLE_TESTABILITY YES
DEBUG_INFORMATION_FORMAT dwarf
GCC_OPTIMIZATION_LEVEL 0
SWIFT_OPTIMIZATION_LEVEL -Onone
SWIFT_ACTIVE_COMPILATION_CONDITIONS DEBUG
SETTINGS
set_settings --config Release <<SETTINGS
DEBUG_INFORMATION_FORMAT dwarf-with-dsym
SWIFT_OPTIMIZATION_LEVEL -O
SWIFT_COMPILATION_MODE wholemodule
VALIDATE_PRODUCT YES
SETTINGS

# SenateCore: the bindings, as their own module. Kept apart from the app
# because the app's code is MainActor by default and the bindings are
# called on the core's threads.
# RustCore runs scripts/build-core.sh on its own, before SenateCore builds:
# inside SenateCore, Xcode would order its framework's processing of the
# xcframework the script writes into a cycle.
x target add-aggregate RustCore
x target phase add-script --target RustCore --name "Build Rust core" \
  --script '"$PROJECT_DIR/scripts/build-core.sh"' \
  --output '$(PROJECT_DIR)/Generated/senate_app_core.swift' \
  --output '$(PROJECT_DIR)/Generated/SenateCore.xcframework' \
  --no-echo-env-vars
x target add SenateCore --product-type framework
x target add-dependency SenateCore RustCore
x group add Generated --path Generated
x group add-file senate_app_core.swift --group Generated
x group add-file SenateCore.xcframework --group Generated
x target phase add --target SenateCore sources
x target phase add --target SenateCore frameworks
x group include senate_app_core.swift --group Generated --target SenateCore --phase 1
x group include SenateCore.xcframework --group Generated --target SenateCore --phase 2
set_settings --target SenateCore <<SETTINGS
PRODUCT_BUNDLE_IDENTIFIER \$(SENATE_IOS_BUNDLE_ID).core
SKIP_INSTALL YES
DYLIB_INSTALL_NAME_BASE @rpath
LD_RUNPATH_SEARCH_PATHS \$(inherited) @executable_path/Frameworks @loader_path/Frameworks
DEFINES_MODULE YES
OTHER_LDFLAGS -liconv -framework Security -framework SystemConfiguration -framework CoreFoundation
SETTINGS

# Senate: the app.
x target add Senate --product-type application
x target phase add --target Senate sources
x target phase add --target Senate resources
x target phase add --target Senate frameworks
x target phase add-copy --target Senate --destination frameworks --name "Embed Frameworks"
x group add Senate --filesystem-path Senate
x group include --group Senate --target Senate
x group exclude Info.plist --group Senate --target Senate
x group add Shared --path ../shared
x group add web --parent Shared
for file in conversation.html conversation.css conversation.js style-senate.css; do
  x group add-file "$file" --group /Shared/web
  x group include "$file" --group /Shared/web --target Senate --phase 2
done
# The Swift shared with the macOS app (theme, mentions, the timeline, the
# conversation engine): synchronized, so every file there is built, as
# the macOS app's project.yml builds the whole folder.
x group add swift --parent Shared --filesystem-path swift
x group include --group /Shared/swift --target Senate
x target add-dependency Senate SenateCore
x group include SenateCore.framework --group Products --target Senate --phase 3
x group include SenateCore.framework --group Products --target Senate --phase 4
xcrun xcodeproj pkg add https://github.com/migueldeicaza/SwiftTerm --exact 1.20.0 \
  --product SwiftTerm --target Senate >/dev/null
set_settings --target Senate <<SETTINGS
PRODUCT_BUNDLE_IDENTIFIER \$(SENATE_IOS_BUNDLE_ID)
PRODUCT_NAME Senate
CODE_SIGN_ENTITLEMENTS Senate.entitlements
INFOPLIST_FILE Senate/Info.plist
INFOPLIST_KEY_UIApplicationSceneManifest_Generation YES
INFOPLIST_KEY_UILaunchScreen_Generation YES
INFOPLIST_KEY_UIApplicationSupportsIndirectInputEvents YES
INFOPLIST_KEY_UISupportedInterfaceOrientations_iPad UIInterfaceOrientationPortrait UIInterfaceOrientationPortraitUpsideDown UIInterfaceOrientationLandscapeLeft UIInterfaceOrientationLandscapeRight
INFOPLIST_KEY_UISupportedInterfaceOrientations_iPhone UIInterfaceOrientationPortrait UIInterfaceOrientationLandscapeLeft UIInterfaceOrientationLandscapeRight
ASSETCATALOG_COMPILER_GLOBAL_ACCENT_COLOR_NAME AccentColor
SWIFT_DEFAULT_ACTOR_ISOLATION MainActor
SWIFT_APPROACHABLE_CONCURRENCY YES
SWIFT_UPCOMING_FEATURE_NONISOLATED_NONSENDING_BY_DEFAULT YES
LD_RUNPATH_SEARCH_PATHS \$(inherited) @executable_path/Frameworks
SETTINGS

# SenateTests: hosted by the app.
x target add SenateTests --product-type unit-test-bundle
x target phase add --target SenateTests sources
x target phase add --target SenateTests frameworks
x group add SenateTests --filesystem-path SenateTests
x group include --group SenateTests --target SenateTests
x target add-dependency SenateTests Senate
set_settings --target SenateTests <<SETTINGS
PRODUCT_BUNDLE_IDENTIFIER \$(SENATE_IOS_BUNDLE_ID).tests
TEST_HOST \$(BUILT_PRODUCTS_DIR)/Senate.app/Senate
BUNDLE_LOADER \$(TEST_HOST)
SWIFT_DEFAULT_ACTOR_ISOLATION MainActor
SWIFT_APPROACHABLE_CONCURRENCY YES
SWIFT_UPCOMING_FEATURE_NONISOLATED_NONSENDING_BY_DEFAULT YES
SETTINGS

xcrun xcprojformatter --update Senate.xcodeproj
# xcodeproj generates fresh target and product IDs on every run. Keep the
# original IDs stable for schemes and user data across regenerations.
perl -0777 -pi -e '
  my %ids = (
    "RustCore" => "B7E9E58830CD4E2C009CB54F",
    "SenateCore" => "B7ECADC730CD4E2D006B856F",
    "Senate" => "B70A034030CD4E3500DEBF52",
    "SenateTests" => "B785F7E130CD4E4B00BA3B6F",
    "<PRODUCTS>/SenateCore.framework" => "B7ECADC830CD4E2D006B856F",
    "<PRODUCTS>/Senate.app" => "B70A034130CD4E3500DEBF52",
    "<PRODUCTS>/SenateTests.xctest" => "B785F7E230CD4E4B00BA3B6F",
  );
  s/("(?:name|path)": "([^"]+)",\s*"id": ")([0-9A-F]+)"/$1 . ($ids{$2} \/\/ $3) . q{"}/ge;
' Senate.xcodeproj/project.xcproj
grep -q '"build-phase": "Senate/copy/Embed Frameworks", "code-sign-on-copy": true' Senate.xcodeproj/project.xcproj

# The shared scheme: build the app, test SenateTests on it. Schemes are
# not the tool's; it names the targets by their ids in the project.
id_of() {
  sed -n "/\"name\": \"$1\",/{n;s/.*\"id\": \"\([0-9A-F]*\)\".*/\1/p;}" Senate.xcodeproj/project.xcproj
}
app_id="$(id_of Senate)"
tests_id="$(id_of SenateTests)"
mkdir -p Senate.xcodeproj/xcshareddata/xcschemes
cat > Senate.xcodeproj/xcshareddata/xcschemes/Senate.xcscheme <<SCHEME
<?xml version="1.0" encoding="UTF-8"?>
<Scheme LastUpgradeVersion = "2700" version = "1.7">
   <BuildAction parallelizeBuildables = "YES" buildImplicitDependencies = "YES">
      <BuildActionEntries>
         <BuildActionEntry buildForTesting = "YES" buildForRunning = "YES" buildForProfiling = "YES" buildForArchiving = "YES" buildForAnalyzing = "YES">
            <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "$app_id" BuildableName = "Senate.app" BlueprintName = "Senate" ReferencedContainer = "container:Senate.xcodeproj">
            </BuildableReference>
         </BuildActionEntry>
      </BuildActionEntries>
   </BuildAction>
   <TestAction buildConfiguration = "Debug" selectedDebuggerIdentifier = "Xcode.DebuggerFoundation.Debugger.LLDB" selectedLauncherIdentifier = "Xcode.DebuggerFoundation.Launcher.LLDB" shouldUseLaunchSchemeArgsEnv = "YES">
      <Testables>
         <TestableReference skipped = "NO">
            <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "$tests_id" BuildableName = "SenateTests.xctest" BlueprintName = "SenateTests" ReferencedContainer = "container:Senate.xcodeproj">
            </BuildableReference>
         </TestableReference>
      </Testables>
   </TestAction>
   <LaunchAction buildConfiguration = "Debug" selectedDebuggerIdentifier = "Xcode.DebuggerFoundation.Debugger.LLDB" selectedLauncherIdentifier = "Xcode.DebuggerFoundation.Launcher.LLDB" launchStyle = "0" useCustomWorkingDirectory = "NO" ignoresPersistentStateOnLaunch = "NO" debugDocumentVersioning = "YES" debugServiceExtension = "internal" allowLocationSimulation = "YES">
      <BuildableProductRunnable runnableDebuggingMode = "0">
         <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "$app_id" BuildableName = "Senate.app" BlueprintName = "Senate" ReferencedContainer = "container:Senate.xcodeproj">
         </BuildableReference>
      </BuildableProductRunnable>
   </LaunchAction>
   <ArchiveAction buildConfiguration = "Release" revealArchiveInOrganizer = "YES">
   </ArchiveAction>
</Scheme>
SCHEME
echo "make-project.sh: wrote $app_dir/Senate.xcodeproj"
