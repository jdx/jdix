find_package(FixtureNative CONFIG REQUIRED NO_CMAKE_PACKAGE_REGISTRY NO_CMAKE_SYSTEM_PACKAGE_REGISTRY)
if(NOT FixtureNative_VERSION STREQUAL "1.2.3")
  message(FATAL_ERROR "Unexpected FixtureNative version")
endif()
