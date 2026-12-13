#
# iOS glue. The version is read from pubspec.yaml so the two never drift.
#
pubspec_version = File.read(File.join(__dir__, '..', 'pubspec.yaml'))[/^version:\s*(\S+)\s*$/, 1]
raise 'photopress.podspec: no version in pubspec.yaml' if pubspec_version.nil?

Pod::Spec.new do |s|
  s.name             = 'photopress'
  s.version          = pubspec_version
  s.summary          = 'PhotoPress on-device photo compression.'
  s.description      = <<-DESC
On-device photo compression (AVIF, at most 80 KB in a 1920x1080 frame), Rust engine via flutter_rust_bridge.
                       DESC
  s.homepage         = 'https://github.com/NeoscoderGit/photopress'
  s.license          = { :type => 'BSD-3-Clause' }
  s.author           = 'Neoscoder'
  s.module_name      = 'photopress'

  s.source           = { :path => '.' }
  s.source_files = 'photopress/Sources/photopress/**/*.swift'
  s.dependency 'Flutter'
  s.platform = :ios, '13.0'
  s.swift_version = '5.0'

  s.script_phase = {
    :name => 'Build Rust library',
    # First argument: relative path to the Rust crate folder, second: library name.
    # The crate sits at ../../crate in the monorepo and at ../rust in the staged pub package.
    :script => 'CRATE=../../crate/bindings/flutter; [ -d "$PODS_TARGET_SRCROOT/$CRATE" ] || CRATE=../rust/bindings/flutter; sh "$PODS_TARGET_SRCROOT/../cargokit/build_pod.sh" "$CRATE" photopress_flutter',
    :execution_position => :before_compile,
    :input_files => ['${BUILT_PRODUCTS_DIR}/cargokit_phony'],
    :output_files => ["${PODS_CONFIGURATION_BUILD_DIR}/photopress/libphotopress_flutter.a"],
  }
  s.pod_target_xcconfig = {
    'DEFINES_MODULE' => 'YES',
    # Flutter.framework does not contain a i386 slice.
    'EXCLUDED_ARCHS[sdk=iphonesimulator*]' => 'i386',
    'OTHER_LDFLAGS' => '-force_load ${PODS_CONFIGURATION_BUILD_DIR}/photopress/libphotopress_flutter.a',
  }
end
