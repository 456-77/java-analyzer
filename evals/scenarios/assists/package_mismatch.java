//? module app
//- /app/src/main/java/com/example/Wrong.java
/*@wrong*/package com.bbb.demo;

class Wrong {
}
//- /app/src/main/java/com/example/NoPackage.java
/*@no_package*/class NoPackage {
}
//- /app/src/main/java/Root.java
/*@root*/package com.bbb.root;

class Root {
}
//? assist change_package wrong ; has "package com.example;"
//? assist add_package no_package ; has "package com.example;"
//? assist change_package root ; lacks "package com.bbb.root;"
