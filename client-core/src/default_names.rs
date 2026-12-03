//! The Name a new instance of a class gets on Roblox when it differs from the
//! class name ("Blur" for BlurEffect, "Value" for StringValue, "Event" for
//! BindableEvent). The server leaves Name out of a replicated instance whose
//! Name is that default, so the client must fill in the same default.
//! Generated from runtime/class-constructors-745.json (the `name` of each
//! creatable class's constructor, 84 classes).

/// Roblox's default Name for `class`.
pub fn default_name(class: &str) -> &str {
    match class {
        "AnimationGraphDefinition" => "Instance",
        "AnimationNodeDefinition" => "Instance",
        "AnimationValueNodeDefinition" => "Instance",
        "AnimationValueOutputDefinition" => "Instance",
        "Annotation" => "Instance",
        "AudioSearchParams" => "Instance",
        "BinaryStringValue" => "Value",
        "BindableEvent" => "Event",
        "BindableFunction" => "Function",
        "BlockMesh" => "Mesh",
        "BloomEffect" => "Bloom",
        "BlurEffect" => "Blur",
        "BodyColors" => "Body Colors",
        "BoolValue" => "Value",
        "BrickColorValue" => "Value",
        "BubbleChatMessageProperties" => "Instance",
        "CFrameValue" => "Value",
        "Color3Value" => "Value",
        "ColorCorrectionEffect" => "ColorCorrection",
        "ColorGradingEffect" => "ColorGrading",
        "CompositeValueCurve" => "Instance",
        "CornerWedgePart" => "CornerWedge",
        "CurveAnimation" => "Instance",
        "CylinderMesh" => "Mesh",
        "DataStoreGetOptions" => "Instance",
        "DataStoreIncrementOptions" => "Instance",
        "DataStoreOptions" => "Instance",
        "DataStoreSetOptions" => "Instance",
        "DepthOfFieldEffect" => "DepthOfField",
        "DoubleConstrainedValue" => "Value",
        "EulerRotationCurve" => "Instance",
        "ExperienceInviteOptions" => "Instance",
        "FileMesh" => "Mesh",
        "FloatCurve" => "Instance",
        "FunctionalTest" => "Instance",
        "GeneratedFolder" => "Folder",
        "GetTextBoundsParams" => "Instance",
        "HiddenSurfaceRemovalAsset" => "Instance",
        "Hint" => "Message",
        "HumanoidController" => "Instance",
        "IntConstrainedValue" => "Value",
        "IntValue" => "Value",
        "IntersectOperation" => "Intersection",
        "MarkerCurve" => "Instance",
        "NegateOperation" => "NegativePart",
        "NumberPose" => "Pose",
        "NumberValue" => "Value",
        "ObjectValue" => "Value",
        "Pants" => "Clothing",
        "PartOperationAsset" => "Instance",
        "Plane" => "PlaneConstraint",
        "RayValue" => "Value",
        "ReflectionMetadata" => "Instance",
        "ReflectionMetadataCallbacks" => "Instance",
        "ReflectionMetadataClass" => "Instance",
        "ReflectionMetadataClasses" => "Instance",
        "ReflectionMetadataEnum" => "Instance",
        "ReflectionMetadataEnumItem" => "Instance",
        "ReflectionMetadataEnums" => "Instance",
        "ReflectionMetadataEvents" => "Instance",
        "ReflectionMetadataFunctions" => "Instance",
        "ReflectionMetadataMember" => "Instance",
        "ReflectionMetadataProperties" => "Instance",
        "ReflectionMetadataYieldFunctions" => "Instance",
        "RotationCurve" => "Instance",
        "Shirt" => "Clothing",
        "ShirtGraphic" => "Shirt Graphic",
        "SpecialMesh" => "Mesh",
        "StateMachineTransitionDefinition" => "Instance",
        "StringValue" => "Value",
        "SunRaysEffect" => "SunRays",
        "TeleportOptions" => "Instance",
        "TextChatMessageProperties" => "Instance",
        "TrussPart" => "Truss",
        "UnionOperation" => "Union",
        "ValueCurve" => "Instance",
        "Vector2Value" => "Value",
        "Vector3Curve" => "Instance",
        "Vector3Value" => "Value",
        "VehicleController" => "Instance",
        "VisualizationMode" => "Instance",
        "VisualizationModeCategory" => "Instance",
        "WedgePart" => "Wedge",
        "WorkspaceAnnotation" => "Instance",
        _ => class,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_defaults() {
        assert_eq!(super::default_name("BlurEffect"), "Blur");
        assert_eq!(super::default_name("StringValue"), "Value");
        assert_eq!(super::default_name("BindableEvent"), "Event");
        assert_eq!(super::default_name("Part"), "Part");
    }
}
