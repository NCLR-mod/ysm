# 0.2.7: import scheduling and animation sampling

Unselected model archives are no longer decrypted or parsed while the player is
in the game or using the quick action wheel. The saved selected model remains
prioritized; opening the full picker resumes the existing bounded catalog queue.
No model is discarded and all geometry, textures and animations are unchanged.
An import log splits elapsed file-read and decode/parse time for diagnosis.

Long animation channels now use cumulative f64 keyframe ends and strict boundary
binary search instead of walking every preceding keyframe. All three JSON,
binary and YSGP2 reader paths build the same index; short or abnormal channels
use the old linear method. Tests compare the previous lookup and actual sampled
rotation/position values bit for bit at duplicate and zero-length boundaries,
and cover the selected-first import scheduler. Native verification is not iOS FPS.
