// A short prefix matches far more plain JDK classes than annotations: the annotations must
// still be offered after an @.
//- /app/Marker.java
package app;

@Re/*@annotation*/
@interface Marker {}
//? complete annotation has Repeatable Retention
//? complete annotation lacks Reader Record
